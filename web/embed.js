import { copyFileSync, readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

const index = 'build/index.html';
let html = readFileSync(index, 'utf8');
for (const ext of ['js', 'css']) {
  const asset = html.match(new RegExp('/(_app/immutable/(?:assets/)?bundle\\.[\\w-]+\\.' + ext + ')'));
  if (!asset) throw Error('Missing SvelteKit bundle for ' + ext);
  copyFileSync(join('build', asset[1]), 'build/app.' + ext);
  html = html.replaceAll(asset[0], '/static/app.' + ext);
}
const boot = html.match(/<script>([\s\S]+?)<\/script>/);
if (!boot || !boot[1].includes('/static/app.js')) throw Error('Unexpected SvelteKit bootstrap');
writeFileSync('build/start.js', boot[1]);
html = html.replace(boot[0], '<script src="/static/start.js"></script>');
if (/<script(?! src=)|<style|\sstyle=|\son\w+=/i.test(html)) throw Error('Inline code in console shell');
writeFileSync(index, html);

const license = readFileSync('src/lib/liquid-glass/LICENSE', 'utf8');
const bundle = readFileSync('build/app.js', 'utf8');
const announcer = bundle.match(/(id="svelte-announcer"[^>]*?) style="([^"]+)"/);
if (announcer) {
  writeFileSync(
    'build/app.css',
    readFileSync('build/app.css', 'utf8') + '\n#svelte-announcer{' + announcer[2] + '}\n',
  );
}
const app = announcer ? bundle.replace(announcer[0], announcer[1]) : bundle;
writeFileSync('build/app.js', `/*! Liquid Glass UI
${license}*/
${app}`);
