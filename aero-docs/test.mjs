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
  for (const path of ['content','public','build.mjs','demo.js','playground.js']) cpSync(path,join(fixture,path),{recursive:true})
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

// Interactive playground embedding & state-machine checks.
assert.ok(read('/docs/aerogrid/workspaces/').includes('<aero-playground></aero-playground>'))
assert.ok(!read('/docs/aerogrid/workspaces.md').includes('<aero-playground>'))
assert.ok(!full.includes('<aero-playground>'))
assert.ok(read('/site.js').includes("customElements.define('aero-playground'"))

const vm = await import('node:vm')
const sandbox = { globalThis: {} }
vm.runInNewContext(readFileSync('playground.js', 'utf8'), sandbox)
const { createState, applyAction, mapKeyEvent } = sandbox.globalThis.__aeroPlayground

const s = createState()
assert.equal(s.active, '1')
assert.equal(s.workspaces['1'].windows.length, 3)
assert.equal(s.workspaces['2'].windows.length, 2)

// Switch workspaces via Alt+2 (using e.code, immune to macOS Option dead keys).
const ws2 = mapKeyEvent({ code: 'Digit2', altKey: true, shiftKey: false, ctrlKey: false, metaKey: false })
applyAction(s, ws2.action, ws2.label)
assert.equal(s.active, '2')
assert.equal(s.completed.workspace, true)
applyAction(s, { type: 'workspace', target: '1' }, 'Alt + 1')
assert.equal(s.active, '1')

// Switch between accordion and tiling (and orientation toggle).
const acc = mapKeyEvent({ code: 'Comma', altKey: true, shiftKey: true, ctrlKey: false, metaKey: false })
applyAction(s, acc.action, acc.label)
assert.equal(s.workspaces['1'].layout, 'accordion')
assert.equal(s.completed.layout, true)
applyAction(s, acc.action, acc.label)
assert.equal(s.workspaces['1'].orientation, 'vertical')
const tiles = mapKeyEvent({ code: 'Period', altKey: true, shiftKey: true, ctrlKey: false, metaKey: false })
applyAction(s, tiles.action, tiles.label)
assert.equal(s.workspaces['1'].layout, 'tiles')
applyAction(s, tiles.action, tiles.label)
assert.equal(s.workspaces['1'].orientation, 'horizontal')

// Change focus (Alt+L) and move window within workspace (Alt+Shift+L).
applyAction(s, mapKeyEvent({ code: 'KeyL', altKey: true, shiftKey: false, ctrlKey: false, metaKey: false }).action, 'Alt + L')
assert.equal(s.workspaces['1'].focusIndex, 1)
assert.equal(s.completed.focus, true)
assert.equal(s.workspaces['1'].windows[1].id, 'terminal')
applyAction(s, mapKeyEvent({ code: 'KeyL', altKey: true, shiftKey: true, ctrlKey: false, metaKey: false }).action, 'Alt + Shift + L')
assert.equal(s.workspaces['1'].focusIndex, 2)
assert.equal(s.workspaces['1'].windows[2].id, 'terminal')
assert.equal(s.completed.move, true)

// Move focused window to workspace 2 (Alt+Shift+2).
applyAction(s, mapKeyEvent({ code: 'Digit2', altKey: true, shiftKey: true, ctrlKey: false, metaKey: false }).action, 'Alt + Shift + 2')
assert.equal(s.workspaces['1'].windows.length, 2)
assert.equal(s.workspaces['2'].windows.length, 3)
assert.equal(s.workspaces['2'].windows.at(-1).id, 'terminal')

// Reset restores initial state.
applyAction(s, { type: 'reset' }, 'Reset')
assert.equal(s.active, '1')
assert.equal(s.workspaces['1'].windows.length, 3)
assert.equal(s.completed.workspace, false)
console.log('Interactive workspace playground tests passed.')
