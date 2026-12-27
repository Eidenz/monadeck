<script lang="ts">
  import { openSettings, openBindings, openGamepad } from "$lib/windows";
  import { beyondPresent } from "$lib/api";
  import { app } from "$lib/state.svelte";

  // How far down the open menu reaches (shadow included), 0 while it's closed.
  // The deck window is only as tall as its content and clips anything past it,
  // so the page grows it to this.
  let { bottom = $bindable(0) }: { bottom?: number } = $props();

  // Reach of the menu's box-shadow below it (offset + blur).
  const SHADOW = 42;

  let open = $state(false);
  let menuEl = $state<HTMLElement>();
  let menuH = $state(0);
  $effect(() => {
    bottom = open && menuEl && menuH ? menuEl.getBoundingClientRect().bottom + SHADOW : 0;
  });

  // Only Beyond owners get the eye-tracking entry. Re-checked each time the menu
  // opens, so plugging the headset in mid-session doesn't need a restart.
  let hasBeyond = $state(false);

  const baseItems = [
    { label: "Settings", run: () => openSettings() },
    { label: "Binding editor", run: () => openBindings() },
    { label: "Gamepad remaps", run: () => openGamepad() },
    { label: "Logs", run: () => openSettings("logs") },
  ];

  // The Beyond / WiVRn entries just deep-link the Settings window to their tab.
  let items = $derived([
    ...baseItems,
    ...(app.config?.backend === "wivrn"
      ? [{ label: "WiVRn headset", run: () => openSettings("wivrn") }]
      : []),
    ...(hasBeyond
      ? [{ label: "Beyond eye tracking", run: () => openSettings("beyond") }]
      : []),
  ]);

  async function toggle() {
    open = !open;
    if (open) {
      try {
        hasBeyond = await beyondPresent();
      } catch {
        hasBeyond = false;
      }
    }
  }

  function pick(run: () => void) {
    open = false;
    run();
  }
</script>

<!-- The window is larger while the menu is open: don't leave it that way over
     whatever the user moved on to. -->
<svelte:window onblur={() => (open = false)} />

<div class="burger">
  <button
    class="trigger state-layer"
    aria-label="Menu"
    aria-expanded={open}
    onclick={toggle}
  >
    <svg width="16" height="16" viewBox="0 0 16 16">
      <path d="M2 4h12M2 8h12M2 12h12" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" />
    </svg>
  </button>

  {#if open}
    <button class="scrim" aria-label="Close menu" onclick={() => (open = false)}></button>
    <div class="menu" role="menu" bind:this={menuEl} bind:offsetHeight={menuH}>
      {#each items as it (it.label)}
        <button class="item state-layer" role="menuitem" onclick={() => pick(it.run)}>
          {it.label}
        </button>
      {/each}
    </div>
  {/if}
</div>

<style>
  .burger {
    position: relative;
  }
  .trigger {
    display: grid;
    place-items: center;
    width: 28px;
    height: 24px;
    border: none;
    background: transparent;
    color: hsl(var(--muted));
    border-radius: var(--radius-s);
  }
  .trigger:hover {
    color: hsl(var(--foreground));
  }
  .scrim {
    position: fixed;
    inset: 0;
    background: transparent;
    border: none;
    z-index: 40;
    cursor: default;
  }
  .menu {
    position: absolute;
    top: 30px;
    left: 0;
    z-index: 50;
    min-width: 160px;
    padding: 5px;
    display: flex;
    flex-direction: column;
    /* opaque for readability over the deck */
    background: hsl(var(--surface));
    border: 1px solid hsl(var(--border));
    border-radius: var(--radius);
    box-shadow: 0 12px 30px hsl(0 0% 0% / 0.5);
  }
  .item {
    text-align: left;
    background: transparent;
    border: none;
    color: hsl(var(--foreground));
    padding: 8px 10px;
    font-size: 13px;
    white-space: nowrap;
    border-radius: var(--radius-s);
  }
</style>
