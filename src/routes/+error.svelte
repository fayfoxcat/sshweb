<svelte:options runes={true} />

<script lang="ts">
  import { page } from "$app/stores";

  import logotypeDark from "$lib/assets/logotype-dark.svg";
  import { withBase } from "$lib/base";
  import { lang, t } from "$lib/i18n";
</script>

<main class="p-4 max-w-xl mx-auto my-6 md:my-12 lg:my-24">
  <img class="h-16 -mx-2" src={logotypeDark} alt="sshweb logo" />

  <div class="space-y-4 mt-6 mb-8 text-zinc-300">
    <p>
      {#if $page.status === 404}
        <b class="text-white">{t($lang, "error.notFound")}</b>
        {t($lang, "error.notFoundHint")}
      {:else}
        <b class="text-white"
          >{t($lang, "error.generic", { status: $page.status })}</b
        >
        {t($lang, "error.genericHint")}
      {/if}
    </p>
    {#if $page.status !== 404}
      <pre class="whitespace-pre-wrap break-all p-3 rounded bg-zinc-900">
{JSON.stringify($page.error, null, 2)}
</pre>
    {/if}
    <p>
      {t($lang, "error.retry")}
      <a
        class="underline text-white"
        href="https://github.com/fayfoxcat/sshweb/issues"
        target="_blank"
        rel="noreferrer">{t($lang, "error.issueLink")}</a
      >{t($lang, "error.issueSuffix")}
    </p>
  </div>

  <a
    href={withBase("/")}
    class="inline-block font-medium px-6 py-2 rounded-full bg-indigo-900 hover:bg-indigo-700"
    >{t($lang, "error.home")}</a
  >
</main>
