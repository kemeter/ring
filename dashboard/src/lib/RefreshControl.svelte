<script lang="ts">
  /**
   * The "updated 5s ago" line and Refresh button of a page header. Polling
   * is the query's job; this only shows when it last landed and forces one.
   */
  import { timeAgo } from '#lib/utils.ts';

  interface Props {
    /** `dataUpdatedAt` of the page's query: 0 until the first answer. */
    updatedAt: number;
    /** True until the first answer, when there is nothing to show yet. */
    pending: boolean;
    refresh: () => unknown;
  }

  let { updatedAt, pending, refresh }: Props = $props();
</script>

{#if updatedAt}
  <span class="refresh-meta">updated {timeAgo(new Date(updatedAt))}</span>
{/if}
<button class="btn-secondary" onclick={() => refresh()} disabled={pending}>
  {pending ? 'loading…' : 'Refresh'}
</button>
