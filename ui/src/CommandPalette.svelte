<script>
  import { untrack } from "svelte";
  import { fuzzyFilter } from "./fuzzy.js";
  import { fetchFileList } from "./fileList.js";

  const basePath = import.meta.env.DEV ? "" : window.location.pathname.replace(/\/$/, "");

  /** @type {{ open: boolean, openFileByPath: (path: string) => void }} */
  let { open = $bindable(false), openFileByPath } = $props();

  /** Session cache of file paths (persists across opens). */
  let allFiles = $state.raw([]);
  let loading = $state(false);
  let loadError = $state("");
  let query = $state("");
  let selected = $state(0);
  /** @type {HTMLInputElement | null} */
  let inputEl = $state(null);
  /** @type {HTMLElement | null} */
  let listEl = $state(null);

  const results = $derived(fuzzyFilter(allFiles, query.trim(), 50));

  /** The running refresh. Closing the palette stops it, so a big project's list
   * doesn't keep sharing the link with the terminal. @type {AbortController|null} */
  let refreshing = null;

  async function refresh() {
    const request = refreshing = new AbortController();
    // Only block the UI with "Indexing…" on the very first load; otherwise refresh silently.
    loading = allFiles.length === 0;
    loadError = "";
    try {
      allFiles = await fetchFileList(basePath, request.signal);
    } catch (e) {
      if (!request.signal.aborted) loadError = String(e instanceof Error ? e.message : e);
    } finally {
      if (refreshing === request) loading = false;
    }
  }

  /** Element focused before the palette opened, restored on dismiss. */
  let prevFocused = null;

  // On open: remember prior focus, reset query/selection, focus the input, show cache + background refresh.
  // `open` is the ONLY tracked dependency; the rest is untracked so refresh()'s async
  // write to `allFiles` cannot retrigger this effect (which would loop fetches forever).
  $effect(() => {
    if (!open) return;
    untrack(() => {
      prevFocused = document.activeElement;
      query = "";
      selected = 0;
      queueMicrotask(() => { inputEl?.focus(); inputEl?.select(); });
      refresh();
    });
    return () => refreshing?.abort();
  });

  // Keep the selection in range as results change (guarded so it never writes an equal value).
  $effect(() => {
    const max = Math.max(0, results.length - 1);
    if (selected > max) selected = max;
  });

  // Dismiss without opening a file — restore focus to wherever it was (e.g. the terminal).
  function close() {
    open = false;
    const el = prevFocused;
    prevFocused = null;
    queueMicrotask(() => { if (el instanceof HTMLElement) el.focus(); });
  }

  function choose(path) {
    if (!path) return;
    prevFocused = null; // opening a file: let the new tab take focus, don't restore.
    open = false;
    openFileByPath(path);
  }

  function scrollSelectedIntoView() {
    queueMicrotask(() => {
      listEl?.querySelector(`[data-idx="${selected}"]`)?.scrollIntoView({ block: "nearest" });
    });
  }

  function onKeydown(e) {
    if (e.key === "ArrowDown") {
      e.preventDefault();
      selected = results.length ? (selected + 1) % results.length : 0;
      scrollSelectedIntoView();
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      selected = results.length ? (selected - 1 + results.length) % results.length : 0;
      scrollSelectedIntoView();
    } else if (e.key === "Enter") {
      e.preventDefault();
      choose(results[selected]?.path);
    } else if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      close();
    }
  }

  /** Break path[from,to) into {text, hit} runs, hit = matched char. */
  function segments(path, hitSet, from, to) {
    const out = [];
    let cur = "";
    let curHit = null;
    for (let i = from; i < to; i++) {
      const hit = hitSet.has(i);
      if (hit !== curHit) {
        if (cur) out.push({ text: cur, hit: curHit });
        cur = "";
        curHit = hit;
      }
      cur += path[i];
    }
    if (cur) out.push({ text: cur, hit: curHit });
    return out;
  }
</script>

{#if open}
  <div class="cmdp-backdrop" role="presentation" onclick={close} onkeydown={close}>
    <div
      class="cmdp"
      role="dialog"
      aria-label="Open file"
      tabindex="-1"
      onclick={(e) => e.stopPropagation()}
      onkeydown={(e) => e.stopPropagation()}>
      <input
        bind:this={inputEl}
        bind:value={query}
        class="cmdp-input"
        type="text"
        placeholder="Search files — space = AND, !exclude…"
        aria-label="Search files by name"
        role="combobox"
        aria-expanded="true"
        aria-controls="cmdp-listbox"
        aria-activedescendant={results.length ? `cmdp-opt-${selected}` : undefined}
        autocomplete="off"
        spellcheck="false"
        onkeydown={onKeydown}
      />
      <div class="cmdp-list" bind:this={listEl} id="cmdp-listbox" role="listbox" tabindex="-1" aria-label="Files">
        {#if loading}
          <div class="cmdp-empty">Indexing files…</div>
        {:else if loadError}
          <div class="cmdp-empty cmdp-error">{loadError}</div>
        {:else if results.length === 0}
          <div class="cmdp-empty">No files found</div>
        {:else}
          {#each results as r, i (r.path)}
            {@const hitSet = new Set(r.positions)}
            {@const slash = r.path.lastIndexOf("/")}
            <div
              class="cmdp-row"
              class:selected={i === selected}
              data-idx={i}
              id={`cmdp-opt-${i}`}
              role="option"
              tabindex="-1"
              aria-selected={i === selected}
              onmouseenter={() => { selected = i; }}
              onkeydown={(e) => {
                if (e.key === "Enter" || e.key === " ") choose(r.path);
              }}
              onclick={() => choose(r.path)}>
              {#if slash >= 0}
                <span class="cmdp-dir">
                  {#each segments(r.path, hitSet, 0, slash + 1) as seg, segmentIndex (segmentIndex)}{#if seg.hit}<mark>{seg.text}</mark>{:else}{seg.text}{/if}{/each}
                </span>
              {/if}
              <span class="cmdp-name">
                {#each segments(r.path, hitSet, slash + 1, r.path.length) as seg, segmentIndex (segmentIndex)}{#if seg.hit}<mark>{seg.text}</mark>{:else}{seg.text}{/if}{/each}
              </span>
            </div>
          {/each}
        {/if}
      </div>
    </div>
  </div>
{/if}
