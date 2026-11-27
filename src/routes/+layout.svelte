<script lang="ts">
  import "../app.css";
  import TitleBar from "$lib/components/TitleBar.svelte";
  import ResizeHandles from "$lib/components/ResizeHandles.svelte";
  import ConfirmDialog from "$lib/components/ConfirmDialog.svelte";
  import FileDialog from "$lib/components/FileDialog.svelte";
  let { children } = $props();
</script>

<div class="flex flex-col h-screen text-foreground overflow-hidden">
  <ResizeHandles />
  <TitleBar />
  <div class="flex-1 min-h-0 overflow-hidden">
    {@render children?.()}
  </div>
  <ConfirmDialog />
  <FileDialog />
</div>
