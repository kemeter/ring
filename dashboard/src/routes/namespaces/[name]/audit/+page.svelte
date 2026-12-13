<script lang="ts">
  import { createQuery } from '@tanstack/svelte-query';
  import { page } from '$app/state';
  import { errorText, queries } from '#lib/queries.ts';
  import RefreshControl from '#lib/RefreshControl.svelte';
  import { formatDate } from '#lib/utils.ts';

  let name = $derived(page.params.name ?? '');
  const query = createQuery(() => queries.namespaceAudit(name));
  let entries = $derived(query.data ?? []);
  let loading = $derived(query.isPending);
  let errorMsg = $derived(errorText(query.error));

  function actionClass(action: string): string {
    if (action === 'delete') return 'warn';
    if (action === 'create') return 'success';
    return '';
  }
</script>

<header class="page-header">
  <div>
    <h1>Audit — {name}</h1>
    <p class="subtitle">Who changed what in this namespace</p>
  </div>
  <div class="header-actions">
    <RefreshControl updatedAt={query.dataUpdatedAt} pending={loading} refresh={query.refetch} />
    <a class="btn-secondary" href="/namespaces">Back</a>
  </div>
</header>

{#if errorMsg}
  <div class="alert">
    <strong>error</strong> {errorMsg}
  </div>
{/if}

{#if !loading && entries.length > 0}
  <section class="card">
    <table>
      <thead>
        <tr>
          <th>When</th>
          <th>User</th>
          <th>Action</th>
          <th>Type</th>
          <th>Target</th>
        </tr>
      </thead>
      <tbody>
        {#each entries as e (e.id)}
          <tr>
            <td class="muted">{formatDate(e.timestamp)}</td>
            <td class="mono">{e.user_id ?? '—'}</td>
            <td>
              <span class="dot-inline {actionClass(e.action)}"></span>{e.action}
            </td>
            <td class="muted">{e.target_type}</td>
            <td class="mono">{e.target_name}</td>
          </tr>
        {/each}
      </tbody>
    </table>
  </section>
{/if}

{#if !loading && entries.length === 0 && !errorMsg}
  <div class="empty">
    <p>No audit entries for <code>{name}</code>.</p>
    <p class="muted">
      Write actions (create / update / delete on deployments, secrets, configs) are recorded here as
      they happen.
    </p>
  </div>
{/if}
