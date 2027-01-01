import { cpSync, mkdirSync, readFileSync, writeFileSync, rmSync } from 'node:fs'
import { dirname } from 'node:path'
import { loader } from 'fumadocs-core/source'
import { marked } from 'marked'
import { gfmHeadingId } from 'marked-gfm-heading-id'

marked.use(gfmHeadingId())
const origin = process.env.SITE_URL ? new URL(process.env.SITE_URL).origin : ''
const products = [
  { id:'aerogrid', name:'AeroGrid', summary:'Tile windows automatically and jump between workspaces.', action:'Learn the shortcuts', first:'workspaces',
    topics:['overview','install','workspaces','shortcuts','configuration','troubleshooting'] },
  { id:'aerocast', name:'AeroCast', summary:'Search for apps and run commands from one palette.', action:'Launch your first app', first:'launch',
    topics:['overview','install','launch','search','shortcuts','configuration','troubleshooting'] }
]
const read = path => readFileSync(path, 'utf8')
const escape = s => s.replaceAll('&','&amp;').replaceAll('<','&lt;').replaceAll('"','&quot;')
const write = (path, value) => {
  mkdirSync(dirname(`dist/${path}`), {recursive:true})
  writeFileSync(`dist/${path}`, value)
}
const files = products.flatMap(product => product.topics.map(topic => {
  const path = `${product.id}/${topic}.md`
  const markdown = read(`content/${path}`).replace(/\r\n?/g,'\n').trim()
  const [heading, description] = markdown.split('\n\n')
  if (!heading.startsWith('# ') || !description) throw Error(path)
  return {type:'page', path, data:{product,topic,title:heading.slice(2),description,markdown}}
}))
const source = loader({baseUrl:'/docs',source:{files}})
const pages = source.getPages()
const group = product => pages.filter(p => p.slugs[0] === product.id)
const pageLink = (p, current) => `<a href="${p.url}/" ${current === p?'aria-current="page"':''}>${p.data.title}</a>`
const menu = (product,current) => group(product).map(p =>
  (p.data.topic==='overview'?'<b>Get started</b>':p.data.topic==='shortcuts'?'<b>Reference</b>':'')+pageLink(p,current)).join('')

rmSync('dist',{recursive:true,force:true})
cpSync('public','dist',{recursive:true})
write('site.js',read('public/site.js')+'\n'+read('demo.js')+'\n'+read('playground.js'))
for (const font of ['source-serif-4','dm-sans','jetbrains-mono']) {
  const dir = `node_modules/@fontsource-variable/${font}`
  cpSync(`${dir}/files/${font}-latin-wght-normal.woff2`,`dist/${font}.woff2`)
  cpSync(`${dir}/LICENSE`,`dist/${font}-license.txt`)
}
function render(path,title,description,body,md='/llms.txt') {
  write(`${path}index.html`,`<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>${escape(title)}</title><meta name="description" content="${escape(description)}">
${origin?`<link rel="canonical" href="${origin}${path}">`:''}
<link rel="preload" as="font" type="font/woff2" href="/dm-sans.woff2" crossorigin>
<link rel="preload" as="font" type="font/woff2" href="/source-serif-4.woff2" crossorigin>
<link rel="preload" as="font" type="font/woff2" href="/jetbrains-mono.woff2" crossorigin>
<link rel="icon" href="/aero.svg"><link rel="stylesheet" href="/style.css">
<link rel="alternate" type="text/markdown" href="${md}"><script src="/site.js" defer></script></head>
<body><a class="skip" href="#main">Skip to content</a><header><nav class="wrap">
<a class="logo" href="/"><img src="/aero.svg" width="34" height="34" alt="">Aero</a>
<details><summary>Tools</summary><div class="pop">${products.map(p=>`<a href="/docs/${p.id}/overview/">${p.name}</a>`).join('')}</div></details>
<a href="/docs/">Docs</a><button id="find" aria-label="Search docs"><i></i><span>Search docs</span><kbd>⌘ K</kbd></button>
</nav></header><main id="main" class="wrap">${body}</main>
<footer class="wrap"><a href="/">Aero</a><a href="/docs/">All guides</a><a href="/llms.txt">llms.txt</a><a href="/llms-full.txt">Full Markdown</a></footer>
<dialog aria-label="Search documentation"><form method="dialog"><input type="search" aria-label="Search guides" placeholder="Search both tools…" autocomplete="off"><button>Close</button></form><div id="results" aria-live="polite"></div></dialog>
</body></html>`)
}
const intro = 'Find an app, place its window, and switch workspaces without reaching for the mouse.'
render('/','Aero — Keyboard tools for your desktop',intro,`
<section class="hero"><div><h1>Your desktop,<br>by keyboard.</h1><p>${intro}</p>
<small>macOS　/　Linux　/　Windows</small></div><img src="/layers.svg" width="360" height="288" alt=""></section>
<aero-demo></aero-demo>
<aero-demo product="cast"></aero-demo>
<div class="products">${products.map(p=>`<section><h2><a href="/docs/${p.id}/overview/">${p.name}</a></h2>
<p>${p.summary}</p><a class="action" href="/docs/${p.id}/${p.first}/">${p.action}　→</a></section>`).join('')}</div>`)
render('/docs/','Documentation · Aero','Installation, guides and shortcuts for AeroGrid and AeroCast.',`
<h1 class="index">Documentation</h1><div class="products">${products.map(p=>`<section><h2>${p.name}</h2><p>${p.summary}</p><div class="menu">${menu(p)}</div></section>`).join('')}</div>`)

let index = '# Aero\n\n> Keyboard tools for macOS, Linux and Windows. Guides describe the source builds unless a release is specified.\n'
const full = [], search = []
for (const product of products) {
  index += `\n## ${product.name}\n\n`
  const items = group(product)
  for (const [i,page] of items.entries()) {
    const {title,description,markdown} = page.data
    const md = `${page.url}.md`
    const raw = markdown.replace(/^# /,`# ${product.name}: `).replaceAll('](/docs/',`](${origin}/docs/`)
    write(md, raw+'\n')
    index += `- [${title}](${origin}${md}): ${description}\n`
    full.push(raw)
    search.push({title,product:product.name,url:page.url+'/',text:markdown})
    const other = products.find(p=>p.id!==product.id)
    const next = items[i+1]
    let content = marked.parse(markdown.slice(markdown.indexOf('\n')+1))
      .replace(/<code>(Alt|Shift|Ctrl|Mod|Enter|Esc|Space|Tab|F10|F2|[A-Z0-9;,=+-])<\/code>/g,'<kbd>$1</kbd>')
    if (product.id==='aerogrid' && page.data.topic==='workspaces') {
      content = content.replace('</p>','</p>\n<aero-playground></aero-playground>')
    }
    render(`${page.url}/`,`${title} · ${product.name}`,description,`
    <div class="docs"><aside><details><summary>${product.name}</summary>
    <div class="pop"><a href="/docs/${other.id}/overview/">${other.name}</a></div></details>
    <div class="menu">${menu(product,page)}</div></aside>
    <article><div class="bar"><a href="/docs/${product.id}/overview/">${product.name}</a>
    <button id="copy" data-md="${md}">Copy Markdown</button></div>
    <details class="mobile"><summary>Browse guides</summary><div class="menu">${menu(product,page)}</div></details>
    <h1>${title}</h1>${content}
    <div class="end"><a href="${md}">View Markdown</a><a href="${next?next.url+'/':'/docs/'}">${next?next.data.title:'All guides'} →</a></div></article></div>`,md)
  }
}
write('llms.txt',index)
write('llms-full.txt',full.join('\n\n---\n\n')+'\n')
write('search.json',JSON.stringify(search))
if (origin) write('sitemap.xml',`<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">${['/','/docs/',...pages.map(p=>p.url+'/')].map(path=>`<url><loc>${origin}${path}</loc></url>`).join('')}</urlset>`)
console.log(`Built ${pages.length} guides and their Markdown exports.`)
