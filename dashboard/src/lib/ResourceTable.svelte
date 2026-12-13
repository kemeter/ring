<script lang="ts" generics="T, K extends readonly unknown[]">
  /**
   * The list-page shell shared by every resource listing: header with
   * refresh-meta, optional namespace filter, error / empty / table states,
   * plus the query that loads and polls the list.
   *
   * Pages own their columns and cells (via the `row` snippet) and nothing
   * else — everything that was duplicated verbatim across the secrets and
   * configs pages lives here instead.
   */
  import { onMount } from 'svelte';
  import type { Snippet } from 'svelte';
  import { page } from '$app/state';
  import { createQuery, type CreateQueryOptions } from '@tanstack/svelte-query';
  import { errorText } from '#lib/queries.ts';
  import RefreshControl from '#lib/RefreshControl.svelte';

  interface Props {
    title: string;
    subtitle: string;
    /** Column headers, in order. `align: 'right'` gets tabular numerals. */
    columns: Array<{ label: string; align?: 'right' }>;
    /** The query of the full list, from `queries` in `#lib/queries.ts`. A
     *  mutation refreshes the table by invalidating its key. */
    query: CreateQueryOptions<T[], Error, T[], K>;
    /** Stable key per item, for keyed `{#each}`. */
    key: (item: T) => string;
    /** Reads the namespace of an item. Omit for resources without one — the
     *  filter bar is then never rendered. */
    namespaceOf?: (item: T) => string;
    /** One `<tr>` per item. */
    row: Snippet<[T]>;
    /** Shown when the list comes back empty. */
    empty: Snippet;
    /** Extra header buttons, such as "New secret". */
    actions?: Snippet;
    /** Shown between the header and the table: create forms, one-time values. */
    toolbar?: Snippet;
  }

  let {
    title,
    subtitle,
    columns,
    query,
    key,
    namespaceOf,
    row,
    empty,
    actions,
    toolbar
  }: Props = $props();

  const list = createQuery(() => query);
  let items = $derived(list.data ?? []);
  let loading = $derived(list.isPending);
  let errorMsg = $derived(errorText(list.error));
  let nsFilter = $state<string>('');

  function syncUrl(): void {
    const params = new URLSearchParams();
    if (nsFilter) {
      params.set('namespace', nsFilter);
    }
    const qs = params.toString();
    history.replaceState(null, '', `${page.url.pathname}${qs ? `?${qs}` : ''}`);
  }

  onMount(() => {
    nsFilter = page.url.searchParams.get('namespace') ?? '';
  });

  function countIn(ns: string): number {
    return namespaceOf ? items.filter((i) => namespaceOf(i) === ns).length : 0;
  }

  let namespaces = $derived(
    namespaceOf
      ? Array.from(new Set(items.map(namespaceOf))).sort((a, b) => a.localeCompare(b))
      : []
  );
  let filtered = $derived(
    namespaceOf && nsFilter ? items.filter((i) => namespaceOf(i) === nsFilter) : items
  );
</script>

<svelte:head><title>Ring · {title}</title></svelte:head>

<header class="page-header">
  <div>
    <h1>{title}</h1>
    <p class="subtitle">{subtitle}</p>
  </div>
  <div class="header-actions">
    <RefreshControl
      updatedAt={list.dataUpdatedAt}
      pending={list.isPending}
      refresh={list.refetch}
    />
    {@render actions?.()}
  </div>
</header>

{@render toolbar?.()}

{#if errorMsg}
  <div class="alert">
    <strong>error</strong> {errorMsg}
  </div>
{/if}

{#if !loading && items.length > 0}
  {#if namespaces.length > 1}
    <div class="filter-bar">
      <label for="ns-filter">Namespace</label>
      <select id="ns-filter" bind:value={nsFilter} onchange={syncUrl}>
        <option value="">All ({items.length})</option>
        {#each namespaces as ns}
          <option value={ns}>{ns} ({countIn(ns)})</option>
        {/each}
      </select>
    </div>
  {/if}

  <section class="card">
    <table>
      <thead>
        <tr>
          {#each columns as col}
            <th class:num={col.align === 'right'}>{col.label}</th>
          {/each}
        </tr>
      </thead>
      <tbody>
        {#each filtered as item (key(item))}
          {@render row(item)}
        {/each}
      </tbody>
    </table>
  </section>
{/if}

{#if !loading && items.length === 0 && !errorMsg}
  <div class="empty">
    {@render empty()}
  </div>
{/if}

<style>
  th.num {
    text-align: right;
    font-variant-numeric: tabular-nums;
  }
</style>
