import {readFileSync, writeFileSync} from 'node:fs'

const read = path => readFileSync(`dist${path}`, 'utf8')
const guides = JSON.parse(read('/search.json'))
const routes = ['/', '/docs/', ...guides.map(g => g.url)]
const pages = {}
const downloads = {}
for (const path of ['/llms.txt','/llms-full.txt',...guides.map(g => g.url.slice(0,-1)+'.md')]) {
  downloads[path] = read(path)
}
const embed = text => text.replace(/\/([\w-]+\.(?:woff2|svg))/g, (_,file) => {
  const mime = file.endsWith('.svg') ? 'image/svg+xml' : 'font/woff2'
  return `data:${mime};base64,${readFileSync(`dist/${file}`).toString('base64')}`
})
for (const path of routes) {
  const page = read(path+'index.html')
  pages[path] = {
    title:page.match(/<title>(.*?)<\/title>/)[1],
    body:embed(page.match(/<main[^>]*>([\s\S]*?)<\/main>/)[1])
  }
}
const licenses = ['dm-sans','jetbrains-mono','source-serif-4'].map(font=>read(`/${font}-license.txt`))
const data = JSON.stringify({guides,pages,downloads,licenses}).replaceAll('<','\\u003c')
const shell = embed(read('/index.html')
  .replace(/<link (?!rel="preload")[^>]+>|<script [^>]+><\/script>/g,'')
  .replace('</head>',`<style>${read('/style.css')}</style></head>`))
const script = `
const offline = ${data}
${read('/site.js')}
const main = document.querySelector('main')
function displayPage() {
  const [path,anchor] = location.hash.slice(1).split('#')
  const page = offline.pages[path] || offline.pages['/']
  dialog.close()
  document.querySelectorAll('details[open]').forEach(d => d.open = false)
  document.title = page.title
  main.innerHTML = page.body
  bindCopy()
  main.tabIndex = -1
  if (path) main.focus({preventScroll:true})
  if (anchor) document.getElementById(anchor)?.scrollIntoView()
  else window.scrollTo(0,0)
}
document.addEventListener('click',event=>{
  const a = event.target.closest('a')
  if (!a) return
  const path = a.getAttribute('href')
  if (path === '#main') {
    event.preventDefault()
    main.focus()
    return
  }
  if (!path.startsWith('/')) return
  event.preventDefault()
  if (Object.hasOwn(offline.downloads,path)) {
    const link = document.createElement('a')
    const blob = new Blob([offline.downloads[path]],{type:'text/plain;charset=utf-8'})
    link.href = URL.createObjectURL(blob)
    link.download = path.slice(1).replaceAll('/','-')
    link.click()
    setTimeout(()=>URL.revokeObjectURL(link.href),30000)
  } else if (location.hash === '#'+path) displayPage()
  else location.hash = path
})
window.addEventListener('hashchange',displayPage)
displayPage()
`
writeFileSync('dist/Aero.html',shell.replace('</body>',()=>`<script>${script}</script></body>`))
