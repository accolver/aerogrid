import assert from 'node:assert/strict'
import { readFileSync, mkdtempSync, cpSync, symlinkSync, writeFileSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { execFileSync } from 'node:child_process'

const read = url => readFileSync(`dist${url}${url.endsWith('/')?'index.html':''}`, 'utf8')
const guides = JSON.parse(read('/search.json'))
const index = read('/llms.txt')
const full = read('/llms-full.txt')
assert.deepEqual(new Set(guides.map(g=>g.product)),new Set(['AeroGrid','AeroCast']))
for (const guide of guides) {
  const md = guide.url.slice(0,-1)+'.md'
  assert.ok(index.includes(md))
  assert.ok(read(guide.url).includes(`type="text/markdown" href="${md}"`))
  assert.ok(full.includes(read(md).trim()))
  assert.ok(read(md).startsWith(`# ${guide.product}: ${guide.title}\n`))
}
for (const path of ['/','/docs/', ...guides.map(g=>g.url)]) {
  const html = read(path)
  assert.equal(html.match(/<h1\b[^>]*>/g)?.length,1,path)
  for (const [,local] of html.matchAll(/(?:href|src)="(\/[^"]*)"/g)) {
    const [url,anchor] = local.split('#')
    const target = read(url)
    if (anchor) assert.ok(target.includes(`id="${anchor}"`),local)
  }
}
console.log('Internal URLs, anchors, headings and Markdown exports passed.')

const fixture = mkdtempSync(join(tmpdir(),'aero-docs-'))
try {
  for (const path of ['content','public','build.mjs','demo.js']) cpSync(path,join(fixture,path),{recursive:true})
  symlinkSync(resolve('node_modules'),join(fixture,'node_modules'),'junction')
  const path = join(fixture,'content/aerogrid/workspaces.md')
  writeFileSync(path,readFileSync(path,'utf8').replace(/\r?\n/g,'\r\n'))
  execFileSync(process.execPath,['build.mjs'],{cwd:fixture,stdio:'inherit'})
  assert.equal(readFileSync(join(fixture,'dist/llms-full.txt'),'utf8'),full)
  console.log('Windows line-ending export parity passed.')
} finally {
  rmSync(fixture,{recursive:true,force:true})
}
for (const id of ['workspaces','shortcuts']) {
  assert.match(read(`/docs/aerogrid/${id}.md`),/Windows keeps .*Tab.*window switcher/)
}
