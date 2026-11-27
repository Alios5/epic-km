<script lang="ts">
  import { getCurrentWindow } from "@tauri-apps/api/window";
  import { invoke } from "@tauri-apps/api/core";
  import { listen } from "@tauri-apps/api/event";
  import { confirmDialog } from "$lib/stores/dialogs";
  import { hasUnsavedChanges, activeProfileName } from "$lib/stores/profile";
  import { saveProfile } from "$lib/stores/profileStorage";
  import { t, locale } from "$lib/stores/i18n";
  import { get } from "svelte/store";
  import { onMount } from "svelte";
  import { getVersion } from "@tauri-apps/api/app";
  import MinusIcon from "@lucide/svelte/icons/minus";
  import SquareIcon from "@lucide/svelte/icons/square";
  import XIcon from "@lucide/svelte/icons/x";
  import CopyIcon from "@lucide/svelte/icons/copy";

  const appWindow = getCurrentWindow();

  let maximized = $state(false);
  let version = $state("");
  let confirmingClose = $state(false);

  onMount(async () => {
    maximized = await appWindow.isMaximized();
    getVersion().then((v) => (version = v)).catch(() => {});

    // "Quitter" from the tray menu: really exit (after the save prompt).
    await listen("quit-requested", async () => {
      if (confirmingClose) return;
      confirmingClose = true;
      await requestQuit();
      confirmingClose = false;
    });
  });

  // Keep the tray menu in the UI language.
  $effect(() => {
    $locale;
    invoke("set_tray_labels", {
      show: $t("tray.show"),
      toggle: $t("tray.toggle"),
      quit: $t("tray.quit"),
    }).catch(() => {});
  });

  async function requestQuit() {
    const dirty = get(hasUnsavedChanges);

    if (dirty) {
      const shouldSave = await confirmDialog({
        title: $t("close.unsavedTitle"),
        message: $t("close.unsavedMsg"),
        kind: "warning",
        okLabel: $t("close.saveAndClose"),
        cancelLabel: $t("close.closeWithoutSaving"),
      });

      if (shouldSave) {
        const name = get(activeProfileName) || $t("editor.defaultName");
        try {
          await saveProfile(name);
        } catch (e) {
          console.error("Failed to save on close:", e);
          // Still allow closing even if save fails
        }
      }
    } else {
      const confirmed = await confirmDialog({
        title: $t("close.confirmTitle"),
        message: $t("close.confirmMsg"),
        kind: "warning",
        okLabel: $t("common.close"),
        cancelLabel: $t("common.cancel"),
      });
      if (!confirmed) return;
    }

    await invoke("quit_app");
  }

  async function checkMaximized() {
    maximized = await appWindow.isMaximized();
    getVersion().then((v) => (version = v)).catch(() => {});
  }

  async function handleMinimize() {
    await appWindow.minimize();
  }

  async function handleToggleMaximize() {
    await appWindow.toggleMaximize();
    await checkMaximized();
  }

  // The X button hides to the notification area; the engine keeps running.
  async function handleClose() {
    await appWindow.hide();
  }
</script>

<div
  class="flex items-center justify-between h-9 px-2 bg-sidebar/80 backdrop-blur-md border-b border-border/40 select-none"
  data-tauri-drag-region
  role="button"
  tabindex="0"
  ondblclick={handleToggleMaximize}
>
  <!-- Left: app identity -->
  <div class="flex items-center gap-2 px-2" data-tauri-drag-region>
    <img src="/logo.svg" alt="Epic KM" class="size-5" draggable="false" />
    <span class="text-sm font-semibold tracking-tight" data-tauri-drag-region>Epic KM</span>
    {#if version}
      <span class="text-[10px] text-muted-foreground/60" data-tauri-drag-region>v{version}</span>
    {/if}
  </div>

  <!-- Right: window controls -->
  <div class="flex items-center">
    <button
      onclick={handleMinimize}
      class="flex items-center justify-center size-8 rounded-sm hover:bg-accent transition-colors"
      aria-label={$t("win.minimize")}
    >
      <MinusIcon class="size-4" />
    </button>
    <button
      onclick={handleToggleMaximize}
      class="flex items-center justify-center size-8 rounded-sm hover:bg-accent transition-colors"
      aria-label={$t("win.maximize")}
    >
      {#if maximized}
        <CopyIcon class="size-3.5" />
      {:else}
        <SquareIcon class="size-3.5" />
      {/if}
    </button>
    <button
      onclick={handleClose}
      class="flex items-center justify-center size-8 rounded-sm hover:bg-destructive hover:text-destructive-foreground transition-colors"
      aria-label={$t("tray.hide")}
      title={$t("tray.hide")}
    >
      <XIcon class="size-4" />
    </button>
  </div>
</div>
