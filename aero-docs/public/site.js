const dialog = document.querySelector('dialog')
const input = dialog.querySelector('input')
const results = document.querySelector('#results')
const find = document.querySelector('#find')
let guides = typeof offline === 'undefined' ? undefined : offline.guides
if (!/Mac|iPhone|iPad/.test(navigator.platform)) find.querySelector('kbd').textContent = 'Ctrl K'

function showResults() {
  if (!guides) return
  const terms = input.value.trim().toLowerCase().split(/\s+/)
  const matches = guides.filter(g => terms.every(t => `${g.product} ${g.text}`.toLowerCase().includes(t)))
  results.replaceChildren()
  if (!matches.length) results.textContent = 'No guides found. Try “workspace” or “launcher”.'
  for (const guide of matches) {
    const link = document.createElement('a')
    const label = document.createElement('small')
    label.textContent = guide.product
    link.href = guide.url
    link.append(label,guide.title)
    results.append(link)
  }
}
find.onclick = async () => {
  dialog.showModal()
  input.value = ''
  input.focus()
  results.textContent = 'Loading guides…'
  try {
    guides ??= await fetch('/search.json').then(response => response.json())
    showResults()
  } catch {
    results.textContent = 'Could not load search. Close and try again, or browse Docs.'
  }
}
input.oninput = showResults
dialog.querySelector('form').onsubmit = e => {
  if (!e.submitter) {
    e.preventDefault()
    results.querySelector('a')?.click()
  }
}
input.onkeydown = e => {
  if (e.key === 'Enter') {
    e.preventDefault()
    results.querySelector('a')?.click()
  }
}
document.addEventListener('keydown', e => {
  if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
    e.preventDefault()
    if (!dialog.open) find.click()
  }
  if (e.key === 'Escape') document.querySelectorAll('details[open]').forEach(d => d.open = false)
  if (!dialog.open || !['ArrowUp','ArrowDown'].includes(e.key)) return
  e.preventDefault()
  const options = [input,...results.querySelectorAll('a')]
  const step = e.key === 'ArrowUp' ? -1 : 1
  options[(options.indexOf(document.activeElement)+options.length+step)%options.length].focus()
})
document.addEventListener('click', e => {
  document.querySelectorAll('details[open]').forEach(d => {
    if (!d.contains(e.target)) d.open = false
  })
  if (e.target === dialog && !dialog.matches(':hover')) dialog.close()
})
function bindCopy() {
const copy = document.querySelector('#copy')
if (copy) {
  copy.setAttribute('aria-live','polite')
  copy.onclick = async () => {
    try {
      const response = typeof offline === 'undefined'
        ? await fetch(copy.dataset.md)
        : new Response(offline.downloads[copy.dataset.md])
      if (!response.ok) throw Error()
      await navigator.clipboard.writeText(await response.text())
      copy.textContent = 'Copied!'
      setTimeout(() => copy.textContent = 'Copy Markdown',1800)
    } catch {
      copy.textContent = 'Use View Markdown below'
    }
  }
}
}
if (typeof offline === 'undefined') bindCopy()
