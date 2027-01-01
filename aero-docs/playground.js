// Interactive browser-based AeroGrid workspace playground.
{
  const INITIAL_WORKSPACES = () => ({
    '1': {
      layout: 'tiles',
      orientation: 'horizontal',
      focusIndex: 0,
      windows: [
        { id: 'editor', title: 'Editor', subtitle: 'src/main.rs', kind: 'code' },
        { id: 'terminal', title: 'Terminal', subtitle: 'cargo test', kind: 'term' },
        { id: 'browser', title: 'Browser', subtitle: 'localhost:4173', kind: 'web' }
      ]
    },
    '2': {
      layout: 'tiles',
      orientation: 'horizontal',
      focusIndex: 0,
      windows: [
        { id: 'notes', title: 'Notes', subtitle: 'roadmap.md', kind: 'notes' },
        { id: 'music', title: 'Music', subtitle: 'Focus Mix', kind: 'music' }
      ]
    }
  })

  const TUTORIAL_STEPS = [
    {
      id: 'workspace',
      label: 'Switch workspaces',
      hint: 'Jump to workspace 2, then back to 1',
      keys: 'Alt + 2',
      action: { type: 'workspace', target: '2' }
    },
    {
      id: 'layout',
      label: 'Switch between accordion and tiling',
      hint: 'Stack windows with Alt + Shift + , or tile with Alt + Shift + .',
      keys: 'Alt + Shift + ,',
      action: { type: 'layout', mode: 'accordion' }
    },
    {
      id: 'focus',
      label: 'Change focus',
      hint: 'Move focus across windows with H / J / K / L',
      keys: 'Alt + L',
      action: { type: 'focus', dir: 'right' }
    },
    {
      id: 'move',
      label: 'Move a window',
      hint: 'Reorder with Alt + Shift + H/J/K/L or send with Alt + Shift + 2',
      keys: 'Alt + Shift + L',
      action: { type: 'move', dir: 'right' }
    }
  ]

  function createState() {
    return {
      active: '1',
      workspaces: INITIAL_WORKSPACES(),
      completed: { workspace: false, layout: false, focus: false, move: false },
      lastKey: 'Ready',
      lastCommand: 'Click the desktop and press a shortcut'
    }
  }

  function applyAction(state, action, keyLabel) {
    const ws = state.workspaces[state.active]
    const setStatus = (cmd, fallbackKey) => {
      state.lastKey = keyLabel || fallbackKey
      state.lastCommand = cmd
    }

    if (action.type === 'reset') {
      const fresh = createState()
      Object.assign(state, fresh)
      state.lastKey = 'Reset'
      state.lastCommand = 'Restored default workspaces'
      return state
    }

    if (action.type === 'workspace') {
      const target = String(action.target)
      if (!state.workspaces[target]) return state
      if (state.active !== target) {
        state.active = target
        state.completed.workspace = true
      }
      setStatus(`workspace ${target}`, `Alt + ${target}`)
      return state
    }

    if (action.type === 'layout') {
      const target = action.mode
      if (ws.layout === target) {
        ws.orientation = ws.orientation === 'horizontal' ? 'vertical' : 'horizontal'
      } else {
        ws.layout = target
      }
      state.completed.layout = true
      setStatus(
        `layout ${target} ${ws.orientation}`,
        target === 'accordion' ? 'Alt + Shift + ,' : 'Alt + Shift + .'
      )
      return state
    }

    if (action.type === 'focus-index') {
      if (action.index >= 0 && action.index < ws.windows.length) {
        if (ws.focusIndex !== action.index) state.completed.focus = true
        ws.focusIndex = action.index
        setStatus(`focus ${ws.windows[action.index].title}`, 'Click')
      }
      return state
    }

    if (action.type === 'focus' || action.type === 'move') {
      if (!ws.windows.length) {
        setStatus('No windows on this workspace', keyLabel || '')
        return state
      }
      const isHoriz = ws.orientation === 'horizontal'
      const validDir = isHoriz
        ? (action.dir === 'left' || action.dir === 'right')
        : (action.dir === 'up' || action.dir === 'down')
      if (!validDir) {
        const expected = isHoriz ? 'H / L' : 'K / J'
        const prefix = action.type === 'move' ? 'Alt + Shift + ' : 'Alt + '
        setStatus(
          `${isHoriz ? 'Horizontal' : 'Vertical'} layout — use ${prefix}${expected}`,
          keyLabel || ''
        )
        return state
      }
      const delta = (action.dir === 'right' || action.dir === 'down') ? 1 : -1
      const next = ws.focusIndex + delta
      if (next < 0 || next >= ws.windows.length) {
        setStatus(`${action.type} ${action.dir} (edge)`, keyLabel || '')
        return state
      }
      if (action.type === 'focus') {
        ws.focusIndex = next
        state.completed.focus = true
        setStatus(`focus ${action.dir}`, keyLabel || '')
      } else {
        const [win] = ws.windows.splice(ws.focusIndex, 1)
        ws.windows.splice(next, 0, win)
        ws.focusIndex = next
        state.completed.move = true
        setStatus(`move ${action.dir}`, keyLabel || '')
      }
      return state
    }

    if (action.type === 'move-to-workspace') {
      const target = String(action.target)
      if (!state.workspaces[target] || !ws.windows.length) return state
      if (target === state.active) {
        setStatus(`Already on workspace ${target}`, `Alt + Shift + ${target}`)
        return state
      }
      const [win] = ws.windows.splice(ws.focusIndex, 1)
      ws.focusIndex = Math.min(ws.focusIndex, Math.max(0, ws.windows.length - 1))
      const dest = state.workspaces[target]
      dest.windows.push(win)
      dest.focusIndex = dest.windows.length - 1
      state.completed.move = true
      setStatus(`move-node-to-workspace ${target} (${win.title})`, `Alt + Shift + ${target}`)
      return state
    }

    return state
  }

  function mapKeyEvent(e) {
    if (e.ctrlKey || e.metaKey) return null
    const shift = e.shiftKey
    switch (e.code) {
      case 'Digit1':
        return shift
          ? { action: { type: 'move-to-workspace', target: '1' }, label: 'Alt + Shift + 1' }
          : { action: { type: 'workspace', target: '1' }, label: 'Alt + 1' }
      case 'Digit2':
        return shift
          ? { action: { type: 'move-to-workspace', target: '2' }, label: 'Alt + Shift + 2' }
          : { action: { type: 'workspace', target: '2' }, label: 'Alt + 2' }
      case 'Comma':
        return { action: { type: 'layout', mode: 'accordion' }, label: 'Alt + Shift + ,' }
      case 'Period':
        return { action: { type: 'layout', mode: 'tiles' }, label: 'Alt + Shift + .' }
      case 'KeyH':
        return shift
          ? { action: { type: 'move', dir: 'left' }, label: 'Alt + Shift + H' }
          : { action: { type: 'focus', dir: 'left' }, label: 'Alt + H' }
      case 'KeyJ':
        return shift
          ? { action: { type: 'move', dir: 'down' }, label: 'Alt + Shift + J' }
          : { action: { type: 'focus', dir: 'down' }, label: 'Alt + J' }
      case 'KeyK':
        return shift
          ? { action: { type: 'move', dir: 'up' }, label: 'Alt + Shift + K' }
          : { action: { type: 'focus', dir: 'up' }, label: 'Alt + K' }
      case 'KeyL':
        return shift
          ? { action: { type: 'move', dir: 'right' }, label: 'Alt + Shift + L' }
          : { action: { type: 'focus', dir: 'right' }, label: 'Alt + L' }
      default:
        return null
    }
  }

  function windowBody(win) {
    if (win.kind === 'code') {
      return `<div class="pg-code" aria-hidden="true">
        <span style="width:72%"></span>
        <span class="pg-indent" style="width:54%"></span>
        <span class="pg-indent" style="width:80%"></span>
        <span style="width:46%"></span>
        <span class="pg-indent" style="width:66%"></span>
      </div>`
    }
    if (win.kind === 'term') {
      return `<div class="pg-term" aria-hidden="true">
        <div>$ cargo test</div>
        <div class="pg-term-ok">ok · 42 passed</div>
      </div>`
    }
    if (win.kind === 'web') {
      return `<div class="pg-web" aria-hidden="true">
        <div class="pg-web-bar">localhost:4173</div>
        <div class="pg-web-hero"></div>
        <div class="pg-web-lines"><span></span><span></span></div>
      </div>`
    }
    if (win.kind === 'notes') {
      return `<div class="pg-notes" aria-hidden="true">
        <div>[x] Tile windows</div>
        <div>[x] Accordion mode</div>
        <div>[ ] Custom gaps</div>
      </div>`
    }
    return `<div class="pg-music" aria-hidden="true">
      <span style="height:34%"></span><span style="height:72%"></span>
      <span style="height:50%"></span><span style="height:88%"></span>
      <span style="height:42%"></span><span style="height:64%"></span>
      <span style="height:30%"></span>
    </div>`
  }

  if (typeof globalThis !== 'undefined') {
    globalThis.__aeroPlayground = { createState, applyAction, mapKeyEvent, TUTORIAL_STEPS }
  }

  if (typeof customElements !== 'undefined' && typeof HTMLElement !== 'undefined') {
    class AeroPlayground extends HTMLElement {
      connectedCallback() {
        const state = createState()
        let active = false

        this.innerHTML = `<section class="pg" aria-label="Interactive AeroGrid playground">
          <div class="pg-top">
            <div class="pg-ws-bar" role="tablist" aria-label="Workspaces">
              <button type="button" class="pg-ws" data-ws="1" role="tab"></button>
              <button type="button" class="pg-ws" data-ws="2" role="tab"></button>
            </div>
            <div class="pg-meta">
              <span class="pg-mode" aria-live="polite"></span>
              <button type="button" class="pg-reset">Reset</button>
            </div>
          </div>
          <div class="pg-stage" tabindex="0" role="application"
            aria-label="AeroGrid desktop simulator. Press Alt+1 or Alt+2 to switch workspaces, Alt+H/J/K/L to change focus, Alt+Shift+H/J/K/L or Alt+Shift+1/2 to move windows, Alt+Shift+Comma for accordion, Alt+Shift+Period for tiles, and Escape to leave.">
            <div class="pg-desktop"></div>
            <div class="pg-capture" aria-live="polite"></div>
          </div>
          <div class="pg-hud" aria-live="polite">
            <kbd class="pg-hud-key"></kbd>
            <span class="pg-hud-cmd"></span>
          </div>
          <div class="pg-guide">
            <div class="pg-guide-head">
              <strong>Try it yourself</strong>
              <span class="pg-progress"></span>
            </div>
            <p class="pg-tip">Click the desktop above to use <kbd>Alt</kbd> shortcuts (or omit <kbd>Alt</kbd> if AeroGrid is already running on your system). Press <kbd>Esc</kbd> to release.</p>
            <ol class="pg-steps"></ol>
          </div>
        </section>`

        const stage = this.querySelector('.pg-stage')
        const desktop = this.querySelector('.pg-desktop')
        const capture = this.querySelector('.pg-capture')
        const modeBadge = this.querySelector('.pg-mode')
        const hudKey = this.querySelector('.pg-hud-key')
        const hudCmd = this.querySelector('.pg-hud-cmd')
        const progress = this.querySelector('.pg-progress')
        const stepsList = this.querySelector('.pg-steps')
        const wsButtons = [...this.querySelectorAll('.pg-ws')]
        const resetBtn = this.querySelector('.pg-reset')

        const render = () => {
          const ws = state.workspaces[state.active]
          stage.classList.toggle('is-active', active)
          capture.textContent = active
            ? 'Keyboard active · Esc to release'
            : 'Click desktop to use keyboard'

          for (const btn of wsButtons) {
            const id = btn.dataset.ws
            const count = state.workspaces[id].windows.length
            const selected = id === state.active
            btn.setAttribute('aria-selected', String(selected))
            btn.classList.toggle('is-current', selected)
            btn.innerHTML = `<span>Workspace ${id}</span><em>${count}</em>`
          }

          const layoutName = ws.layout === 'accordion' ? 'Accordion' : 'Tiles'
          const orientName = ws.orientation === 'horizontal' ? 'Horizontal' : 'Vertical'
          modeBadge.textContent = `${layoutName} · ${orientName}`

          desktop.className = `pg-desktop is-${ws.layout} is-${ws.orientation}`
          if (!ws.windows.length) {
            const other = state.active === '1' ? '2' : '1'
            desktop.innerHTML = `<div class="pg-empty">Workspace ${state.active} is empty.<br>Press <kbd>Alt</kbd> + <kbd>${other}</kbd> to switch to workspace ${other}.</div>`
          } else {
            desktop.innerHTML = ws.windows.map((win, idx) => {
              const focused = idx === ws.focusIndex
              const collapsed = ws.layout === 'accordion' && !focused
              return `<div class="pg-win${focused ? ' is-focused' : ''}${collapsed ? ' is-collapsed' : ''}" data-idx="${idx}">
                <div class="pg-win-bar">
                  <span class="pg-dots" aria-hidden="true"><i></i><i></i><i></i></span>
                  <span class="pg-win-title">${win.title}</span>
                  <span class="pg-win-sub">${win.subtitle}</span>
                </div>
                <div class="pg-win-body">${windowBody(win)}</div>
              </div>`
            }).join('')
          }

          hudKey.textContent = state.lastKey
          hudCmd.textContent = state.lastCommand

          const doneCount = TUTORIAL_STEPS.filter(s => state.completed[s.id]).length
          progress.textContent = doneCount === TUTORIAL_STEPS.length
            ? 'All 4 completed'
            : `${doneCount} / ${TUTORIAL_STEPS.length} done`
          progress.classList.toggle('is-done', doneCount === TUTORIAL_STEPS.length)

          stepsList.innerHTML = TUTORIAL_STEPS.map(step => {
            const done = state.completed[step.id]
            return `<li class="${done ? 'is-done' : ''}">
              <span class="pg-check" aria-hidden="true">${done ? '✓' : ''}</span>
              <div class="pg-step-copy">
                <strong>${step.label}</strong>
                <span>${step.hint}</span>
              </div>
              <button type="button" class="pg-try" data-step="${step.id}">${step.keys}</button>
            </li>`
          }).join('')
        }

        const run = (action, label) => {
          applyAction(state, action, label)
          render()
        }

        wsButtons.forEach(btn => {
          btn.onclick = () => {
            stage.focus()
            run({ type: 'workspace', target: btn.dataset.ws }, `Alt + ${btn.dataset.ws}`)
          }
        })

        resetBtn.onclick = () => {
          run({ type: 'reset' }, 'Reset')
          stage.focus()
        }

        desktop.onclick = e => {
          stage.focus()
          const card = e.target.closest('.pg-win')
          if (!card) return
          run({ type: 'focus-index', index: Number(card.dataset.idx) }, 'Click')
        }

        stepsList.onclick = e => {
          const btn = e.target.closest('.pg-try')
          if (!btn) return
          const step = TUTORIAL_STEPS.find(s => s.id === btn.dataset.step)
          if (!step) return
          stage.focus()
          if (step.id === 'workspace') {
            const nextWs = state.active === '1' ? '2' : '1'
            run({ type: 'workspace', target: nextWs }, `Alt + ${nextWs}`)
          } else if (step.id === 'layout') {
            const ws = state.workspaces[state.active]
            const nextMode = ws.layout === 'tiles' ? 'accordion' : 'tiles'
            run({ type: 'layout', mode: nextMode }, nextMode === 'accordion' ? 'Alt + Shift + ,' : 'Alt + Shift + .')
          } else if (step.id === 'focus') {
            const ws = state.workspaces[state.active]
            const dir = ws.orientation === 'horizontal'
              ? (ws.focusIndex < ws.windows.length - 1 ? 'right' : 'left')
              : (ws.focusIndex < ws.windows.length - 1 ? 'down' : 'up')
            const key = { left: 'H', down: 'J', up: 'K', right: 'L' }[dir]
            run({ type: 'focus', dir }, `Alt + ${key}`)
          } else if (step.id === 'move') {
            const ws = state.workspaces[state.active]
            const dir = ws.orientation === 'horizontal'
              ? (ws.focusIndex < ws.windows.length - 1 ? 'right' : 'left')
              : (ws.focusIndex < ws.windows.length - 1 ? 'down' : 'up')
            const key = { left: 'H', down: 'J', up: 'K', right: 'L' }[dir]
            run({ type: 'move', dir }, `Alt + Shift + ${key}`)
          }
        }

        stage.onfocus = () => { active = true; render() }
        stage.onblur = () => { active = false; render() }

        stage.onkeydown = e => {
          if (e.key === 'Escape') {
            e.preventDefault()
            stage.blur()
            return
          }
          const mapped = mapKeyEvent(e)
          if (!mapped) return
          e.preventDefault()
          e.stopPropagation()
          run(mapped.action, mapped.label)
        }

        render()
      }
    }
    customElements.define('aero-playground', AeroPlayground)
  }
}
