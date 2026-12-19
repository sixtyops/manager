<script>
  import Icon from './Icon.svelte';
  import { go } from './api';
  let { title, sub = '', icon = '', to, onclick, tag = '', tone = '' } = $props();
</script>

<button
  class="row item"
  title={[title, sub, tag].filter(Boolean).join(' · ')}
  onclick={onclick ?? (() => go(to))}
>
  {#if icon}<Icon name={icon} tone="iris" />{/if}
  <span class="grow">
    {title}{#if sub}<small>{sub}</small>{/if}
  </span>
  {#if tag}<span class={tone} title={tag}>{tag}</span>{/if}
  <Icon name="chev" />
</button>
