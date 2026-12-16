<!-- @component SSH fixed port forwarding (`-L` / `-R`) manager modal.
     Local forwards always bind 127.0.0.1 only (loopback security floor). -->
<script lang="ts">
  import {
    ArrowLeftRightIcon,
    PlusIcon,
    RefreshCwIcon,
    TrashIcon,
    XIcon,
  } from "$lib/icons";

  import { servers } from "$lib/connections";
  import { hostKeyPrompt, hostKeyPromptFrom } from "$lib/hostkey";
  import { lang, t } from "$lib/i18n";
  import {
    createForward,
    deleteForward,
    listForwards,
    type ForwardKind,
    type ForwardStatus,
  } from "$lib/ops";
  import { makeToast, toastError } from "$lib/toast";
  import Dialog from "./Dialog.svelte";

  interface Props {
    open: boolean;
    onClose: () => void;
  }

  let { open, onClose }: Props = $props();

  let forwards = $state<ForwardStatus[]>([]);
  let loading = $state(false);
  let creating = $state(false);

  let serverId = $state("");
  let kind = $state<ForwardKind>("local");
  let localHost = $state("127.0.0.1");
  let localPort = $state(13306);
  let remoteHost = $state("127.0.0.1");
  let remotePort = $state(3306);

  async function refresh() {
    loading = true;
    try {
      forwards = await listForwards();
    } catch (err) {
      toastError(err);
    } finally {
      loading = false;
    }
  }

  $effect(() => {
    if (open) {
      if (!serverId && $servers.servers.length > 0) {
        serverId = $servers.servers[0].id;
      }
      void refresh();
    }
  });

  async function submit(event: SubmitEvent) {
    event.preventDefault();
    if (!serverId) {
      makeToast({ kind: "error", message: t($lang, "ops.fwdNeedServer") });
      return;
    }
    creating = true;
    try {
      const created = await createForward({
        serverId,
        kind,
        localHost:
          kind === "local" ? "127.0.0.1" : localHost.trim() || "127.0.0.1",
        localPort: Number(localPort) || 0,
        remoteHost: remoteHost.trim() || "127.0.0.1",
        remotePort: Number(remotePort) || 0,
      });
      forwards = [...forwards, created];
      makeToast({ kind: "success", message: t($lang, "ops.fwdStarted") });
    } catch (err) {
      const prompt = hostKeyPromptFrom(err);
      if (prompt) hostKeyPrompt.set(prompt);
      else toastError(err);
    } finally {
      creating = false;
    }
  }

  async function stop(id: string) {
    try {
      await deleteForward(id);
      forwards = forwards.filter((f) => f.id !== id);
      makeToast({ kind: "info", message: t($lang, "ops.fwdStopped") });
    } catch (err) {
      toastError(err);
    }
  }
</script>

<Dialog {open} {onClose} z={75} panelClass="w-full max-w-3xl px-4">
  <div
    class="flex max-h-[82vh] w-full flex-col overflow-hidden rounded-lg border border-zinc-700 bg-zinc-900 shadow-2xl"
  >
    <div
      class="flex items-center justify-between gap-2 border-b border-zinc-800 px-4 py-2.5"
    >
      <div class="flex items-center gap-2">
        <ArrowLeftRightIcon size="16" class="text-sky-400" />
        <h3 class="text-sm font-medium text-zinc-100">
          {t($lang, "ops.fwdTitle")}
        </h3>
      </div>
      <div class="flex items-center gap-1.5">
        <button
          type="button"
          class="rounded p-1 text-zinc-400 hover:bg-zinc-700 hover:text-zinc-100"
          onclick={refresh}
          title={t($lang, "ops.healthRefresh")}
        >
          <RefreshCwIcon size="14" class={loading ? "animate-spin" : ""} />
        </button>
        <button
          type="button"
          class="rounded p-1 text-zinc-400 hover:bg-zinc-700 hover:text-zinc-100"
          onclick={onClose}
          title={t($lang, "common.close")}
        >
          <XIcon size="15" />
        </button>
      </div>
    </div>

    <form
      class="border-b border-zinc-800 bg-zinc-950/60 p-4 text-xs"
      onsubmit={submit}
    >
      <div class="grid grid-cols-1 gap-2.5 sm:grid-cols-2">
        <label class="flex flex-col gap-1">
          <span class="text-zinc-400">{t($lang, "ops.fwdServer")}</span>
          <select
            class="rounded border border-zinc-700 bg-zinc-900 px-2.5 py-1.5 text-zinc-100 outline-none"
            bind:value={serverId}
          >
            {#if $servers.servers.length === 0}
              <option value="">{t($lang, "servers.empty")}</option>
            {:else}
              {#each $servers.servers as s (s.id)}
                <option value={s.id}>{s.name} ({s.username}@{s.host})</option>
              {/each}
            {/if}
          </select>
        </label>

        <label class="flex flex-col gap-1">
          <span class="text-zinc-400">{t($lang, "ops.fwdDirection")}</span>
          <select
            class="rounded border border-zinc-700 bg-zinc-900 px-2.5 py-1.5 text-zinc-100 outline-none"
            bind:value={kind}
          >
            <option value="local">{t($lang, "ops.fwdLocalDesc")}</option>
            <option value="remote">{t($lang, "ops.fwdRemoteDesc")}</option>
          </select>
        </label>

        <div class="grid grid-cols-[1fr_96px] gap-2">
          <label class="flex flex-col gap-1">
            <span class="text-zinc-400">{t($lang, "ops.fwdLocalHost")}</span>
            <input
              type="text"
              class="rounded border border-zinc-700 bg-zinc-900 px-2 py-1.5 font-mono text-zinc-100 outline-none disabled:opacity-50"
              disabled={kind === "local"}
              value={kind === "local" ? "127.0.0.1" : localHost}
              oninput={(e) => (localHost = e.currentTarget.value)}
            />
          </label>
          <label class="flex flex-col gap-1">
            <span class="text-zinc-400">{t($lang, "ops.fwdLocalPort")}</span>
            <input
              type="number"
              min={kind === "local" ? 0 : 1}
              max={65535}
              class="rounded border border-zinc-700 bg-zinc-900 px-2 py-1.5 font-mono text-zinc-100 outline-none"
              bind:value={localPort}
            />
          </label>
        </div>

        <div class="grid grid-cols-[1fr_96px] gap-2">
          <label class="flex flex-col gap-1">
            <span class="text-zinc-400">{t($lang, "ops.fwdRemoteHost")}</span>
            <input
              type="text"
              class="rounded border border-zinc-700 bg-zinc-900 px-2 py-1.5 font-mono text-zinc-100 outline-none"
              bind:value={remoteHost}
            />
          </label>
          <label class="flex flex-col gap-1">
            <span class="text-zinc-400">{t($lang, "ops.fwdRemotePort")}</span>
            <input
              type="number"
              min={1}
              max={65535}
              class="rounded border border-zinc-700 bg-zinc-900 px-2 py-1.5 font-mono text-zinc-100 outline-none"
              bind:value={remotePort}
            />
          </label>
        </div>
      </div>

      <div class="mt-3 flex items-center justify-between gap-2">
        <span class="text-[11px] text-zinc-500">
          {t($lang, "ops.fwdLoopbackHint")}
        </span>
        <button
          type="submit"
          disabled={creating || !serverId}
          class="inline-flex items-center gap-1 rounded bg-indigo-600 px-3 py-1.5 text-xs font-medium text-white hover:bg-indigo-500 disabled:opacity-40"
        >
          {#if creating}
            <RefreshCwIcon size="12" class="animate-spin" />
          {:else}
            <PlusIcon size="12" />
          {/if}
          <span>{t($lang, "ops.fwdCreate")}</span>
        </button>
      </div>
    </form>

    <div
      class="slim-scroll min-h-0 flex-1 divide-y divide-zinc-800/70 overflow-y-auto"
    >
      {#if forwards.length === 0}
        <div class="py-10 text-center text-xs text-zinc-500">
          {t($lang, "ops.fwdEmpty")}
        </div>
      {:else}
        {#each forwards as fwd (fwd.id)}
          <div
            class="flex items-center justify-between gap-3 px-4 py-2.5 text-xs"
          >
            <div class="min-w-0 flex-1">
              <div class="flex items-center gap-2">
                <span
                  class="rounded px-1.5 py-0.5 font-mono text-[10px] font-semibold {fwd.kind ===
                  'local'
                    ? 'bg-sky-950/70 text-sky-300'
                    : 'bg-purple-950/70 text-purple-300'}"
                >
                  {fwd.kind === "local" ? "-L" : "-R"}
                </span>
                <span class="font-medium text-zinc-200">{fwd.serverName}</span>
                <span class="truncate font-mono text-[11px] text-zinc-500">
                  {fwd.serverKey}
                </span>
              </div>
              <div class="mt-1 font-mono text-[11px] text-zinc-300">
                {#if fwd.kind === "local"}
                  {fwd.localHost}:{fwd.localPort} → {fwd.remoteHost}:{fwd.remotePort}
                {:else}
                  {fwd.remoteHost}:{fwd.remotePort} → {fwd.localHost}:{fwd.localPort}
                {/if}
              </div>
            </div>
            <button
              type="button"
              class="rounded p-1.5 text-red-400 hover:bg-red-900/40"
              onclick={() => stop(fwd.id)}
              title={t($lang, "ops.fwdStop")}
            >
              <TrashIcon size="14" />
            </button>
          </div>
        {/each}
      {/if}
    </div>
  </div>
</Dialog>
