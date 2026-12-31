<script lang="ts">
  import {
    AlertTriangleIcon,
    BoxIcon,
    RefreshCwIcon,
    SaveIcon,
    XIcon,
  } from "$lib/icons";
  import { lang, t } from "$lib/i18n";
  import {
    fetchContainerInspect,
    recreateContainer,
    type ContainerInspectDetail,
  } from "$lib/ops";
  import { navProgress } from "$lib/progress";
  import { makeToast } from "$lib/toast";
  import Dialog from "../Dialog.svelte";

  interface Props {
    open: boolean;
    sessionName?: string;
    activeId?: number;
    runtime: string;
    containerId: string;
    containerName: string;
    onClose: () => void;
    onRecreated: () => void;
  }

  let {
    open,
    sessionName = "",
    activeId = -1,
    runtime,
    containerId,
    containerName,
    onClose,
    onRecreated,
  }: Props = $props();

  let loading = $state(false);
  let saving = $state(false);
  let error = $state("");
  let detail = $state<ContainerInspectDetail | null>(null);

  // Editable fields
  let name = $state("");
  let image = $state("");
  let restartPolicy = $state("no");
  let networkMode = $state("bridge");
  let workingDir = $state("");
  let privileged = $state(false);
  let portsText = $state("");
  let mountsText = $state("");
  let envText = $state("");
  let cmdText = $state("");

  function linesToList(text: string): string[] {
    return text
      .split(/\r?\n/)
      .map((s) => s.trim())
      .filter((s) => s.length > 0);
  }

  async function loadInspect() {
    if (!open || !runtime || !containerId) return;
    loading = true;
    error = "";
    const done = navProgress.start();
    try {
      const res = await fetchContainerInspect({
        session: sessionName || undefined,
        sid: activeId >= 0 ? activeId : undefined,
        runtime,
        containerId,
      });
      detail = res;
      name = res.name || containerName;
      image = res.image;
      restartPolicy = res.restartPolicy || "no";
      networkMode = res.networkMode || "bridge";
      workingDir = res.workingDir || "";
      privileged = res.privileged;
      portsText = res.ports.join("\n");
      mountsText = res.mounts.join("\n");
      envText = res.env.join("\n");
      cmdText = res.cmd.join("\n");
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    } finally {
      loading = false;
      done();
    }
  }

  $effect(() => {
    if (open && containerId) {
      void loadInspect();
    }
  });

  async function handleSave() {
    if (saving || !detail) return;
    saving = true;
    error = "";
    const done = navProgress.start();
    try {
      await recreateContainer({
        session: sessionName || undefined,
        sid: activeId >= 0 ? activeId : undefined,
        runtime,
        containerId,
        name: name.trim(),
        image: image.trim(),
        restartPolicy: restartPolicy.trim(),
        networkMode: networkMode.trim(),
        workingDir: workingDir.trim(),
        privileged,
        ports: linesToList(portsText),
        mounts: linesToList(mountsText),
        env: linesToList(envText),
        cmd: linesToList(cmdText),
      });
      makeToast({
        kind: "success",
        message: t($lang, "monitor.ctrRecreateOk", { name: name.trim() }),
      });
      onRecreated();
      onClose();
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    } finally {
      saving = false;
      done();
    }
  }
</script>

<Dialog {open} {onClose} z={90} panelClass="w-full max-w-3xl px-4">
  <div
    class="flex max-h-[86vh] flex-col overflow-hidden rounded-lg border border-zinc-700 bg-zinc-900 text-xs text-zinc-200 shadow-2xl"
  >
    <!-- Header -->
    <div
      class="flex items-center justify-between gap-2 border-b border-zinc-800 px-4 py-3"
    >
      <div class="flex min-w-0 items-center gap-2">
        <BoxIcon size="16" class="shrink-0 text-sky-400" />
        <div class="min-w-0">
          <h3 class="truncate text-sm font-medium text-zinc-100">
            {t($lang, "monitor.ctrEditTitle")}
          </h3>
          <p class="truncate font-mono text-[11px] text-zinc-400">
            {runtime} · {containerName} ({containerId})
          </p>
        </div>
      </div>
      <button
        type="button"
        class="icon-btn !h-7 !w-7 shrink-0"
        onclick={onClose}
        title={t($lang, "common.close")}
      >
        <XIcon size="14" />
      </button>
    </div>

    <!-- Body -->
    <div class="min-h-0 flex-1 overflow-y-auto p-4">
      <div
        class="mb-3 flex items-start gap-2 rounded-md border border-amber-900/60 bg-amber-950/35 px-3 py-2 text-[11px] text-amber-200/90"
      >
        <AlertTriangleIcon size="14" class="mt-0.5 shrink-0 text-amber-400" />
        <span>{t($lang, "monitor.ctrEditHint")}</span>
      </div>

      {#if error}
        <p
          class="mb-3 rounded border border-red-900/60 bg-red-950/40 px-3 py-2 font-mono text-xs text-red-300"
        >
          {error}
        </p>
      {/if}

      {#if loading}
        <div
          class="flex items-center justify-center gap-2 py-12 text-xs text-zinc-400"
        >
          <RefreshCwIcon size="14" class="animate-spin" />
          <span>{t($lang, "common.loading")}</span>
        </div>
      {:else if detail}
        <!-- Read-only metadata strip -->
        <div
          class="mb-4 grid grid-cols-2 gap-2 rounded-md border border-zinc-800 bg-zinc-950/70 p-2.5 text-[11px] sm:grid-cols-4"
        >
          <div>
            <span class="text-zinc-500">状态</span>
            <p class="mt-0.5 font-mono text-zinc-200">{detail.state || "-"}</p>
          </div>
          <div>
            <span class="text-zinc-500">主机名</span>
            <p class="mt-0.5 truncate font-mono text-zinc-200">
              {detail.hostname || "-"}
            </p>
          </div>
          <div>
            <span class="text-zinc-500">网络列表</span>
            <p class="mt-0.5 truncate font-mono text-sky-300">
              {detail.networks.join(", ") || detail.networkMode || "-"}
            </p>
          </div>
          <div>
            <span class="text-zinc-500">Entrypoint</span>
            <p
              class="mt-0.5 truncate font-mono text-zinc-300"
              title={detail.entrypoint.join(" ")}
            >
              {detail.entrypoint.join(" ") || "-"}
            </p>
          </div>
        </div>

        <!-- Editable core settings -->
        <div class="grid grid-cols-1 gap-3 sm:grid-cols-2">
          <label class="flex flex-col gap-1">
            <span class="text-[11px] text-zinc-400">容器名称</span>
            <input
              type="text"
              bind:value={name}
              class="rounded-md border border-zinc-700 bg-zinc-950 px-2.5 py-1.5 font-mono text-xs text-zinc-100 outline-none focus:border-indigo-500"
            />
          </label>
          <label class="flex flex-col gap-1">
            <span class="text-[11px] text-zinc-400">镜像 (Image)</span>
            <input
              type="text"
              bind:value={image}
              class="rounded-md border border-zinc-700 bg-zinc-950 px-2.5 py-1.5 font-mono text-xs text-zinc-100 outline-none focus:border-indigo-500"
            />
          </label>
          <label class="flex flex-col gap-1">
            <span class="text-[11px] text-zinc-400">网络模式 (Network)</span>
            <input
              type="text"
              bind:value={networkMode}
              placeholder="bridge / host / none / 自定义网络"
              class="rounded-md border border-zinc-700 bg-zinc-950 px-2.5 py-1.5 font-mono text-xs text-zinc-100 outline-none focus:border-indigo-500"
            />
          </label>
          <label class="flex flex-col gap-1">
            <span class="text-[11px] text-zinc-400">重启策略 (Restart)</span>
            <select
              bind:value={restartPolicy}
              class="rounded-md border border-zinc-700 bg-zinc-950 px-2.5 py-1.5 font-mono text-xs text-zinc-100 outline-none focus:border-indigo-500"
            >
              <option value="no">no</option>
              <option value="always">always</option>
              <option value="unless-stopped">unless-stopped</option>
              <option value="on-failure">on-failure</option>
            </select>
          </label>
          <label class="flex flex-col gap-1">
            <span class="text-[11px] text-zinc-400">工作目录 (WorkingDir)</span>
            <input
              type="text"
              bind:value={workingDir}
              placeholder="/app"
              class="rounded-md border border-zinc-700 bg-zinc-950 px-2.5 py-1.5 font-mono text-xs text-zinc-100 outline-none focus:border-indigo-500"
            />
          </label>
          <label class="flex items-center gap-2 self-end pb-1.5">
            <input
              type="checkbox"
              bind:checked={privileged}
              class="h-3.5 w-3.5 rounded border-zinc-600 bg-zinc-950 accent-indigo-500"
            />
            <span class="text-xs text-zinc-300">特权模式 (--privileged)</span>
          </label>
        </div>

        <!-- Ports / Mounts / Env / Cmd -->
        <div class="mt-3 grid grid-cols-1 gap-3 sm:grid-cols-2">
          <label class="flex flex-col gap-1">
            <span class="text-[11px] text-zinc-400"
              >端口映射（每行一条，如 8080:80/tcp）</span
            >
            <textarea
              rows="4"
              bind:value={portsText}
              class="rounded-md border border-zinc-700 bg-zinc-950 p-2 font-mono text-[11px] text-zinc-100 outline-none focus:border-indigo-500"
            ></textarea>
          </label>
          <label class="flex flex-col gap-1">
            <span class="text-[11px] text-zinc-400"
              >挂载卷（每行一条，如 /host:/container:rw）</span
            >
            <textarea
              rows="4"
              bind:value={mountsText}
              class="rounded-md border border-zinc-700 bg-zinc-950 p-2 font-mono text-[11px] text-zinc-100 outline-none focus:border-indigo-500"
            ></textarea>
          </label>
          <label class="flex flex-col gap-1 sm:col-span-2">
            <span class="text-[11px] text-zinc-400"
              >环境变量（每行一条，KEY=VALUE）</span
            >
            <textarea
              rows="5"
              bind:value={envText}
              class="rounded-md border border-zinc-700 bg-zinc-950 p-2 font-mono text-[11px] text-zinc-100 outline-none focus:border-indigo-500"
            ></textarea>
          </label>
          <label class="flex flex-col gap-1 sm:col-span-2">
            <span class="text-[11px] text-zinc-400"
              >启动参数 Cmd（每行一个参数，留空使用镜像默认）</span
            >
            <textarea
              rows="2"
              bind:value={cmdText}
              class="rounded-md border border-zinc-700 bg-zinc-950 p-2 font-mono text-[11px] text-zinc-100 outline-none focus:border-indigo-500"
            ></textarea>
          </label>
        </div>
      {/if}
    </div>

    <!-- Footer -->
    <div
      class="flex items-center justify-end gap-2 border-t border-zinc-800 px-4 py-2.5"
    >
      <button
        type="button"
        class="btn-secondary-sm"
        onclick={onClose}
        disabled={saving}
      >
        {t($lang, "common.cancel")}
      </button>
      <button
        type="button"
        class="btn-primary-sm inline-flex items-center gap-1.5"
        onclick={() => void handleSave()}
        disabled={loading || saving || !detail || !name.trim() || !image.trim()}
      >
        {#if saving}
          <RefreshCwIcon size="12" class="animate-spin" />
          <span>{t($lang, "monitor.ctrRecreating")}</span>
        {:else}
          <SaveIcon size="12" />
          <span>{t($lang, "monitor.ctrSaveRecreate")}</span>
        {/if}
      </button>
    </div>
  </div>
</Dialog>
