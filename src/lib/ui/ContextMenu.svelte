<script lang="ts">
  import { cubicOut } from "svelte/easing";
  import { fly } from "svelte/transition";
  import {
    ArchiveIcon,
    ChevronRightIcon,
    ClipboardIcon,
    CopyIcon,
    DownloadIcon,
    FilePlusIcon,
    FileSearchIcon,
    FolderPlusIcon,
    InfoIcon,
    LinkIcon,
    PlusIcon,
    ScissorsIcon,
    ScrollTextIcon,
    TerminalIcon,
    TrashIcon,
    TypeIcon,
    UploadCloudIcon,
    UploadIcon,
    VideoIcon,
  } from "$lib/icons";

  import { lang, t } from "$lib/i18n";

  interface Props {
    x: number;
    y: number;
    /** Size of the current selection (drives disabled states). */
    selectedCount: number;
    /** Whether a copy/cut is available to paste. */
    canPaste: boolean;
    /** True when the clipboard is a cut (paste becomes "移动"). */
    pasteMove: boolean;
    /** When pasting into a specific folder (right-clicked a folder), its name —
     *  shown in the paste tooltip; null pastes into the current directory. */
    pasteTargetName?: string | null;
    /** True when exactly one regular file is selected (enables Tail viewer). */
    canTail?: boolean;
    /** True when exactly one `.cast` recording file is selected. */
    canPlayCast?: boolean;
    /** True when exactly one supported archive file is selected. */
    canExtract?: boolean;
    onClose: () => void;
    /** Fired with a menu action id after the menu is closed. */
    onAction: (action: string) => void;
  }

  let {
    x,
    y,
    selectedCount,
    canPaste,
    pasteMove,
    pasteTargetName = null,
    canTail = false,
    canPlayCast = false,
    canExtract = false,
    onClose,
    onAction,
  }: Props = $props();

  let newSubmenuOpen = $state(false);

  const FLYOUT_WIDTH = 180;
  const EDGE_MARGIN = 4;

  let el = $state<HTMLDivElement>();
  let placed = $state<{ left: number; top: number } | null>(null);
  let flipFlyout = $state(false);

  $effect(() => {
    if (!el) return;
    const rect = el.getBoundingClientRect();
    const width = rect.width;
    const height = rect.height;
    const nextLeft = Math.max(
      EDGE_MARGIN,
      Math.min(x, window.innerWidth - width - EDGE_MARGIN),
    );
    const nextTop = Math.max(
      EDGE_MARGIN,
      Math.min(y, window.innerHeight - height - EDGE_MARGIN),
    );
    const roomRight = window.innerWidth - (nextLeft + width + EDGE_MARGIN);
    const roomLeft = nextLeft - EDGE_MARGIN;
    flipFlyout = roomRight < FLYOUT_WIDTH && roomLeft > roomRight;
    placed = { left: nextLeft, top: nextTop };
  });

  function fire(action: string) {
    onClose();
    onAction(action);
  }

  function stopClick(event: MouseEvent, action: string) {
    event.stopPropagation();
    fire(action);
  }

  function menuItemClass(disabled: boolean): string {
    return disabled
      ? "flex w-full items-center gap-2 px-3 py-1.5 text-left text-sm text-zinc-600"
      : "flex w-full items-center gap-2 px-3 py-1.5 text-left text-sm text-zinc-300 transition-colors hover:bg-zinc-700 hover:text-zinc-100";
  }
</script>

<!-- svelte-ignore a11y_no_static_element_interactions -->
<div
  class="fixed z-[90] w-56 rounded-md border border-zinc-700 bg-zinc-900 py-1 shadow-xl"
  class:invisible={!placed}
  class:ctx-pop={Boolean(placed)}
  bind:this={el}
  style:left={`${placed?.left ?? x}px`}
  style:top={`${placed?.top ?? y}px`}
  oncontextmenu={(event) => event.preventDefault()}
>
  <!-- Group 1: 新建、上传、下载、属性（无横线分隔） -->
  <!-- 新建 (flyout: 新建文件 / 新建文件夹) -->
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div
    class="relative"
    onmouseenter={() => (newSubmenuOpen = true)}
    onmouseleave={() => (newSubmenuOpen = false)}
  >
    <button
      class="flex w-full items-center gap-2 px-3 py-1.5 text-left text-sm text-zinc-300 transition-colors hover:bg-zinc-700 hover:text-zinc-100 {newSubmenuOpen
        ? 'bg-zinc-700 text-zinc-100'
        : ''}"
      onclick={(event) => stopClick(event, "newFile")}
      title={t($lang, "file.titleNewMenu")}
    >
      <PlusIcon size="14" class="shrink-0" />
      <span class="flex-1">{t($lang, "file.menuNew")}</span>
      <ChevronRightIcon size="14" class="shrink-0 text-zinc-500" />
    </button>
    {#if newSubmenuOpen}
      <!-- svelte-ignore a11y_no_static_element_interactions -->
      <div
        class="absolute top-0 z-[95] w-44 rounded-md border border-zinc-700 bg-zinc-900 py-1 shadow-xl {flipFlyout
          ? 'right-full'
          : 'left-full'}"
        transition:fly={{
          x: flipFlyout ? 4 : -4,
          duration: 110,
          easing: cubicOut,
        }}
        onmouseleave={() => (newSubmenuOpen = false)}
      >
        <button
          class={menuItemClass(false)}
          onclick={(event) => stopClick(event, "newFile")}
          title={t($lang, "file.titleNewFile")}
        >
          <FilePlusIcon size="14" class="shrink-0" />
          <span>{t($lang, "file.menuNewFile")}</span>
        </button>
        <button
          class={menuItemClass(false)}
          onclick={(event) => stopClick(event, "newDir")}
          title={t($lang, "file.titleNewFolder")}
        >
          <FolderPlusIcon size="14" class="shrink-0" />
          <span>{t($lang, "file.menuNewFolder")}</span>
        </button>
      </div>
    {/if}
  </div>
  <!-- 上传（无二级菜单：主区域上传文件，右侧快捷上传文件夹） -->
  <div
    class="flex w-full items-center text-sm text-zinc-300 transition-colors hover:bg-zinc-700/80"
  >
    <button
      class="flex min-w-0 flex-1 items-center gap-2 py-1.5 pl-3 pr-2 text-left transition-colors hover:text-zinc-100"
      onclick={(event) => stopClick(event, "uploadFiles")}
      title={t($lang, "file.titleUploadFiles")}
    >
      <UploadIcon size="14" class="shrink-0" />
      <span class="truncate">{t($lang, "file.menuUpload")}</span>
    </button>
    <button
      class="mr-1.5 inline-flex shrink-0 items-center gap-1 rounded px-1.5 py-0.5 text-[11px] text-zinc-400 transition-colors hover:bg-zinc-600/80 hover:text-zinc-100"
      onclick={(event) => stopClick(event, "uploadFolder")}
      title={t($lang, "file.titleUploadFolder")}
    >
      <UploadCloudIcon size="12" class="shrink-0" />
      <span>{t($lang, "file.menuUploadFolderShort")}</span>
    </button>
  </div>
  <button
    class={menuItemClass(selectedCount === 0)}
    disabled={selectedCount === 0}
    onclick={(event) => stopClick(event, "download")}
    title={t($lang, "file.titleDownload")}
  >
    <DownloadIcon size="14" class="shrink-0" />
    <span>{t($lang, "file.menuDownload")}</span>
  </button>
  <button
    class={menuItemClass(false)}
    onclick={(event) => stopClick(event, "properties")}
    title={t($lang, "file.titleProperties")}
  >
    <InfoIcon size="14" class="shrink-0" />
    <span>{t($lang, "file.menuProperties")}</span>
  </button>

  <!-- Group 2: 重命名、剪切、复制、粘贴、删除 -->
  <div class="my-1 border-t border-zinc-800"></div>
  <button
    class={menuItemClass(selectedCount !== 1)}
    disabled={selectedCount !== 1}
    onclick={(event) => stopClick(event, "rename")}
    title={t($lang, "file.titleRename")}
  >
    <TypeIcon size="14" class="shrink-0" />
    <span>{t($lang, "file.menuRename")}</span>
  </button>
  <button
    class={menuItemClass(selectedCount === 0)}
    disabled={selectedCount === 0}
    onclick={(event) => stopClick(event, "cut")}
    title={t($lang, "file.titleCut")}
  >
    <ScissorsIcon size="14" class="shrink-0" />
    <span>{t($lang, "file.menuCut")}</span>
  </button>
  <button
    class={menuItemClass(selectedCount === 0)}
    disabled={selectedCount === 0}
    onclick={(event) => stopClick(event, "copy")}
    title={t($lang, "file.titleCopy")}
  >
    <CopyIcon size="14" class="shrink-0" />
    <span>{t($lang, "file.menuCopy")}</span>
  </button>
  <button
    class={menuItemClass(!canPaste)}
    disabled={!canPaste}
    onclick={(event) => stopClick(event, "paste")}
    title={pasteTargetName
      ? t($lang, "file.titlePasteInto", { dir: pasteTargetName })
      : t($lang, "file.titlePaste")}
  >
    <ClipboardIcon size="14" class="shrink-0" />
    <span
      >{pasteMove
        ? t($lang, "file.menuPasteMove")
        : t($lang, "file.menuPaste")}</span
    >
  </button>
  <button
    class={menuItemClass(selectedCount === 0)}
    disabled={selectedCount === 0}
    onclick={(event) => stopClick(event, "delete")}
    title={t($lang, "file.titleDelete")}
  >
    <TrashIcon size="14" class="shrink-0" />
    <span>{t($lang, "file.menuDelete")}</span>
  </button>

  <!-- Group 3: 解压（单独分类） -->
  <div class="my-1 border-t border-zinc-800"></div>
  <button
    class={menuItemClass(!canExtract)}
    disabled={!canExtract}
    onclick={(event) => stopClick(event, "extract")}
    title={t($lang, "file.titleExtract")}
  >
    <ArchiveIcon size="14" class="shrink-0" />
    <span>{t($lang, "file.menuExtract")}</span>
  </button>

  <!-- Group 4: 尾部预览、目录搜索（及 .cast 回放） -->
  <div class="my-1 border-t border-zinc-800"></div>
  {#if canPlayCast}
    <button
      class={menuItemClass(false)}
      onclick={(event) => stopClick(event, "playCast")}
      title={t($lang, "file.titlePlayCast")}
    >
      <VideoIcon size="14" class="shrink-0 text-indigo-400" />
      <span>{t($lang, "file.menuPlayCast")}</span>
    </button>
  {/if}
  <button
    class={menuItemClass(!canTail)}
    disabled={!canTail}
    onclick={(event) => stopClick(event, "tail")}
    title={t($lang, "file.titleTail")}
  >
    <ScrollTextIcon size="14" class="shrink-0" />
    <span>{t($lang, "file.menuTail")}</span>
  </button>
  <button
    class={menuItemClass(false)}
    onclick={(event) => stopClick(event, "grep")}
    title={t($lang, "file.titleGrep")}
  >
    <FileSearchIcon size="14" class="shrink-0" />
    <span>{t($lang, "file.menuGrep")}</span>
  </button>

  <!-- Group 5: 复制绝对路径、目录中启动会话 -->
  <div class="my-1 border-t border-zinc-800"></div>
  <button
    class={menuItemClass(false)}
    onclick={(event) => stopClick(event, "copyPath")}
    title={t($lang, "file.titleCopyPath")}
  >
    <LinkIcon size="14" class="shrink-0" />
    <span>{t($lang, "file.menuCopyPath")}</span>
  </button>
  <button
    class={menuItemClass(false)}
    onclick={(event) => stopClick(event, "sshInDir")}
    title={t($lang, "file.titleSshInDir")}
  >
    <TerminalIcon size="14" class="shrink-0" />
    <span>{t($lang, "file.menuSshInDir")}</span>
  </button>
</div>

<style>
  @keyframes ctx-pop {
    from {
      opacity: 0;
      transform: scale(0.96);
    }
    to {
      opacity: 1;
      transform: scale(1);
    }
  }
  .ctx-pop {
    transform-origin: top left;
    animation: ctx-pop 110ms cubic-bezier(0.16, 1, 0.3, 1);
  }
</style>
