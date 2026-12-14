<script lang="ts">
  import { Widget } from "@dockbar/lib";
  import { t, locale } from "./i18n/index.ts";
  import {
    settings,
    appPickerState,
    isPinned,
    pinApp,
    unpinApp,
    closePicker,
  } from "./state.svelte.ts";
  import FileIcon from "libs/ui/svelte/components/Icon/FileIcon.svelte";

  $effect(() => {
    Widget.getCurrent().ready();
  });

  $effect(() => {
    locale.set(settings.value.language);
  });

  let searchInput: HTMLInputElement;

  $effect(() => {
    // reset the filter and focus the box each time the picker is shown
    appPickerState.search = "";
    searchInput?.focus();
  });

  function onkeydown(e: KeyboardEvent) {
    if (e.key === "Escape") {
      closePicker();
    }
  }
</script>

<!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
<div class="slu-std-popover app-picker" onkeydown={onkeydown}>
  <!-- drag region: hold and move to reposition the picker window -->
  <div class="drag-bar" data-tauri-drag-region>
    <span class="picker-title">{$t("title")}</span>
  </div>

  <input
    bind:this={searchInput}
    bind:value={appPickerState.search}
    class="search-box"
    type="text"
    data-skin="default"
    placeholder={$t("search_placeholder")}
    spellcheck="false"
  />

  {#if appPickerState.loading}
    <div class="picker-empty">{$t("empty_loading")}</div>
  {:else if appPickerState.filtered.length === 0}
    <div class="picker-empty">{$t("empty")}</div>
  {:else}
    <!-- the grid is the main body: all installed apps, the search box only filters -->
    <div class="apps-grid">
      {#each appPickerState.filtered as app, index (app.umid ?? app.path.toString())}
        {@const pinned = isPinned(app)}
        <button
          data-skin="default"
          class="app-entry"
          class:pinned
          style:--stagger-index={index}
          title={pinned ? $t("unpin_action") : app.displayName}
          onclick={() => (pinned ? unpinApp(app) : pinApp(app))}
        >
          <span class="app-icon-wrap">
            <FileIcon class="app-icon" path={app.path.toString() || null} umid={app.umid} />
            {#if pinned}
              <span class="pinned-badge" title={$t("pinned")}>✓</span>
            {/if}
          </span>
          <span class="app-name">{app.displayName}</span>
        </button>
      {/each}
    </div>
  {/if}
</div>

<style>
  .app-picker {
    display: flex;
    flex-direction: column;
    gap: var(--spacing-s);
    width: 460px;
    height: 420px;
  }

  .drag-bar {
    display: flex;
    align-items: center;
    flex-shrink: 0;
    height: 28px;
    /* net over the popover padding so the drag area reaches the window edges */
    margin: calc(-1 * var(--spacing-xs));
    padding: 0 var(--spacing-xs);
    border-radius: var(--radius-m) var(--radius-m) 0 0;
    cursor: grab;
    user-select: none;
  }

  .drag-bar:active {
    cursor: grabbing;
  }

  .picker-title {
    font-weight: 600;
  }

  .apps-grid {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(72px, 1fr));
    gap: var(--spacing-xs);
    flex: 1;
    align-content: start;
    overflow-y: auto;
    overscroll-behavior: contain;
    padding: var(--spacing-2xs);
    margin: calc(-1 * var(--spacing-2xs));
  }

  .picker-empty {
    flex: 1;
    display: flex;
    align-items: center;
    justify-content: center;
    opacity: 0.7;
  }

  .app-entry {
    position: relative;
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: var(--spacing-2xs);
    padding: var(--spacing-xs) var(--spacing-2xs);
    border: none;
    border-radius: var(--radius-m);
    background: transparent;
    cursor: pointer;
    text-align: center;
    transition: background-color 120ms ease, transform 120ms ease;
  }

  .app-entry:hover {
    background: var(--dockbar-std-ui-hover-overlay);
  }

  .app-entry:active {
    transform: scale(0.94);
  }

  /* already-pinned apps dim out instead of getting an outline ring */
  .app-entry.pinned {
    opacity: 0.45;
  }

  .app-entry.pinned:hover {
    opacity: 0.75;
  }

  .app-icon-wrap {
    position: relative;
    display: flex;
  }

  .app-icon {
    width: 36px;
    height: 36px;
  }

  .pinned-badge {
    position: absolute;
    top: -6px;
    right: -8px;
    display: flex;
    align-items: center;
    justify-content: center;
    width: 14px;
    height: 14px;
    font-size: 9px;
    line-height: 1;
    color: var(--dockbar-std-ui-fg-color);
    background-color: var(--system-accent-color);
    border-radius: var(--radius-full);
    pointer-events: none;
  }

  .app-name {
    max-width: 100%;
    font-size: 0.7rem;
    line-height: 1.2;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    pointer-events: none;
  }

  .search-box {
    flex-shrink: 0;
  }

  /*
   * Open animation, replayed on every show. The window toggles `data-widget-hidden`
   * on :root (see Widget visibility); `@starting-style` alone can't be used because
   * the document mounts while the window is still hidden. The whole popover scales
   * in while each grid entry fades up with a small stagger (capped so late rows
   * don't wait visibly; scrolling keeps revealing entries instantly).
   */
  @media (prefers-reduced-motion: no-preference) {
    .app-picker {
      transition: opacity 180ms ease, scale 180ms cubic-bezier(0.34, 1.3, 0.64, 1);
      transform-origin: bottom center;
    }
    :root[data-widget-hidden] .app-picker {
      opacity: 0;
      scale: 0.92;
    }

    .app-entry {
      transition: background-color 120ms ease, transform 120ms ease,
        opacity 160ms ease calc(var(--stagger-index, 0) * 14ms),
        translate 160ms ease calc(var(--stagger-index, 0) * 14ms);
    }
    :root[data-widget-hidden] .app-entry {
      opacity: 0;
      translate: 0 6px;
      transition-delay: 0ms;
    }
  }
</style>
