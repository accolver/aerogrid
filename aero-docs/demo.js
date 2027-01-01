// Draw on a flat desktop in local coordinates, then project it like the hero.
{
  const ink = '#292b23', paper = '#fffdf5', orange = '#ff802f'
  const gridChapters = [
    ['Workspaces','Switch between entire layouts. Each workspace keeps its windows in place.','Alt + 2','Alt + 1'],
    ['Tiling','Open another window and the others resize to share the available space.','New window','New window'],
    ['Accordions','Stack windows with their edges visible. Change focus to bring another window forward.','Alt + Shift + ,','Alt + H'],
    ['Floating windows','Lift a window out of the grid. The remaining tiles expand underneath it.','Alt + Shift + ;  →  F','Move window']
  ]
  const castChapters = [
    ['Launch apps','Press Alt + Space, type “term” and hit Enter to open Terminal.','Alt + Space','Enter'],
    ['Find files','Choose Search Files, type part of a filename and open the matching document.','Search Files','Enter'],
    ['Switch windows','Use Search Windows to focus an open window by its title, even when several belong to the same app.','Search Windows','Enter'],
    ['Quick math','Type “20% off 150” for an instant answer. Press Enter to copy 120.','Alt + Space','Enter']
  ]
  const searches = [
    ['term','Terminal','Application','Terminal settings'],
    ['brief','Design brief.pdf','Document','Project brief.pdf'],
    ['budget','Budget · May','Spreadsheet','Budget · April'],
    ['20% off 150','120','Answer','']
  ]
  const ease = n => {
    const t = Math.min(1,Math.max(0,n))
    return t*t*t*(10+t*(-15+6*t))
  }
  const mix = (a,b,t) => a+(b-a)*t
  const blend = (a,b,t) => a.map((v,i)=>mix(v,b[i],t))
  const grid = [[10,10,158,198],[176,10,134,95],[176,113,134,95]]
  const split = [[10,10,146,198],[164,10,146,198]]
  const stacked = [[10,10,250,198],[35,10,250,198],[60,10,250,198]]

  function draw(ctx,index,t,focus) {
    const step = (start,length=.16) => ease((t-start)/length)
    const path = (points,fill,stroke=ink,width=1.8) => {
      ctx.beginPath()
      points.forEach(([x,y],i)=>i?ctx.lineTo(x,y):ctx.moveTo(x,y))
      if (fill) { ctx.closePath();ctx.fillStyle=fill;ctx.fill() }
      if (stroke) { ctx.lineWidth=width;ctx.strokeStyle=stroke;ctx.stroke() }
    }
    const box = (x,y,w,h,color,r=3) => {
      ctx.beginPath();ctx.roundRect(x,y,w,h,r);ctx.fillStyle=color;ctx.fill()
    }
    const dot = (x,y,r,color) => {
      ctx.beginPath();ctx.arc(x,y,r,0,2*Math.PI);ctx.fillStyle=color;ctx.fill()
    }
    const project = (x,y,z) => [259+x-y,65+(x+y)*.48-z]
    function slab([x,y,w,h],z,d,top,side) {
      const corners = height => [[x,y],[x+w,y],[x+w,y+h],[x,y+h]].map(([a,b])=>project(a,b,height))
      const [a,b,c,e] = corners(z)
      const [,f,g,j] = corners(z-d)
      path([e,c,g,j],side)
      path([b,c,g,f],side)
      path([a,b,c,e],top)
    }
    function pane(rect,id,focus=false,lift=0) {
      const [x,y,w,h] = rect
      const z = 9+lift
      const [left,top] = project(x,y,z)
      const color = focus ? ink : '#646657'
      if (lift>5) {
        ctx.save()
        ctx.setLineDash([4,5])
        for (const [u,v] of [[x,y+h],[x+w,y],[x+w,y+h]]) {
          path([project(u,v,z-5),project(u,v,1)],null,'#726b5e',1.2)
        }
        ctx.restore()
      }
      ctx.save()
      ctx.transform(1,.48,-1,.48,left,top+z-1)
      box(3,2,w,h,`rgba(56,39,14,${.15-lift*.001})`,0)
      ctx.restore()
      slab(rect,z,5,focus?orange:paper,focus?'#d95815':'#dedccf')
      ctx.save()
      ctx.transform(1,.48,-1,.48,left,top)
      ctx.beginPath();ctx.rect(1,1,w-2,h-2);ctx.clip()
      path([[0,21],[w,21]],null,ink,1.4)
      for (let i=0;i<3;i++) dot(10+8*i,11,2.3,ink)
      box(w-22,10,13,2,ink)
      const cy=(h+21)/2
      if (id===0) {
        // Editor with a narrow gutter and repeating lines of code.
        box(0,22,24,h-22,'#2a211016',0)
        for (let i=0;i<Math.floor((h-38)/13);i++) {
          const indent=[0,12,24,12,0,0][i%6]
          dot(12,36+13*i,2,color)
          box(33+indent,34+13*i,(w-55-indent)*[.84,.47,.95,.66,.36,.59][i%6],4,i%3===0?ink:focus?'#a53e10':'#bdbbac')
        }
      } else if (id===1) {
        const s=Math.min(w*.27,(h-26)*.51)
        dot(w*.62,cy-s*.42,s*.23,focus?paper:orange)
        path([[w/2-s,cy+s*.55],[w/2-s*.24,cy-s*.56],[w/2+s*.17,cy+s*.06],[w/2+s*.52,cy-s*.22],[w/2+s,cy+s*.55]],focus?'#ffb270':'#e4e3d5')
      } else if (id===2) {
        for(let i=-9;i<=9;i++) {
          const length=(h-30)*(.16+.56*Math.pow(Math.cos(i*.79+t*8),2))*(1-Math.abs(i)/14)
          box(w/2+i*w*.04-1.6,cy-length/2,3.2,length,ink)
        }
      } else {
        const r=Math.min(w,h)*.24
        dot(w/2,cy,r,ink);dot(w/2,cy,r*.67,paper);dot(w/2,cy,r*.21,orange)
        path([[w/2,cy],[w/2+r*.8,cy-r*.8]],null,ink,3)
      }
      ctx.restore()
    }
    function board() {
      slab([0,0,320,218],-10,3,'#e8e6d9','#dedccf')
      slab([0,0,320,218],0,9,'#f1efe3','#d7d5c9')
    }
    ctx.clearRect(0,0,620,400)
    ctx.lineJoin='round';ctx.lineCap='round'
    if (index===0) {
      const slide = step(.1,.19)-step(.58,.19)
      for (const n of [0,1]) {
        const offset=n-slide
        if(Math.abs(offset)>=1) continue
        ctx.save()
        ctx.translate(offset*650,Math.abs(offset)*24)
        board()
        if (n===0) {
          const close=step(.8,.12)
          ctx.save()
          ctx.globalAlpha=1-close
          pane(grid[1],1,false,close*25)
          pane(grid[2],2,false,close*35)
          ctx.restore()
          pane(blend(grid[0],[10,10,300,198],step(.84,.16)),0,true)
        }
        else {
          pane([10,10,111,198],3)
          pane([129,10,181,198],1,true)
        }
        ctx.restore()
      }
      return
    }
    board()
    if (index===1) {
      const first=step(.08,.21),second=step(.48,.22)
      pane(blend([10,10,300,198],blend(split[0],grid[0],second),first),0,first<.5)
      const appear = (rect,id,progress,active) => {
        if (progress<=0) return
        ctx.save()
        ctx.globalAlpha=progress
        pane(rect,id,active,42*(1-progress))
        ctx.restore()
      }
      appear(blend(split[1],grid[1],second),1,step(.19,.18),second<.5)
      appear(grid[2],2,step(.59,.18),true)
    } else if (index===2) {
      const expand=step(.03,.19)-step(.81,.19)
      const order=[[2,1,0],[0,2,1],[0,1,2]][focus]
      for(const i of order) {
        pane(blend(grid[i],stacked[i],expand),i,i===focus,expand*(i===focus?8:0))
      }
    } else {
      const lift=step(.07,.18)-step(.85,.15)
      const reflow=step(.17,.2)-step(.8,.14), move=step(.49,.25)-step(.8,.17)
      const focused = t>.04 && t<.98
      for (const i of [0,1]) pane(blend(grid[i],split[i],reflow),i,!focused && i===0)
      const floating=blend([143,88,146,102],[45,55,146,102],move)
      pane(blend(grid[2],floating,lift),2,focused,lift*64+Math.sin(move*Math.PI)*9)
    }
  }

  // Blend two complete stacking orders so no window jumps across its neighbors.
  function drawAccordion(ctx,buffer,t) {
    const first=t<.47
    const outgoing=first?2:1
    const fade=ease((t-(first?.31:.53))/.10)
    if (fade===0 || fade===1) {
      draw(ctx,2,t,outgoing-fade)
      return
    }
    draw(ctx,2,t,outgoing)
    draw(buffer,2,t,outgoing-1)
    ctx.save()
    ctx.globalCompositeOperation='destination-in'
    ctx.globalAlpha=1-fade
    ctx.fillStyle=ink
    ctx.fillRect(0,0,620,400)
    ctx.globalCompositeOperation='lighter'
    ctx.globalAlpha=fade
    ctx.drawImage(buffer.canvas,0,0,620,400)
    ctx.restore()
  }

  function drawCast(ctx,index,t) {
    const [query,result,kind,other]=searches[index]
    const step=(start,length)=>ease((t-start)/length)
    const typed=Math.floor(query.length*Math.min(1,Math.max(0,(t-.08)/.29)))
    const reveal=step(index===3?.37:.23,.13)
    const enter=step(.58,.15)
    const end=step(.87,.13)
    const press=step(.55,.05)-step(.60,.07)
    const rect=(x,y,w,h,r,fill,outline=true)=>{
      ctx.beginPath()
      ctx.roundRect(x,y,w,h,r)
      ctx.fillStyle=fill
      ctx.fill()
      if (outline) ctx.stroke()
    }
    const line=(...points)=>{
      ctx.beginPath()
      points.forEach(([x,y],i)=>i?ctx.lineTo(x,y):ctx.moveTo(x,y))
      ctx.stroke()
    }
    const label=(value,x,y,size,weight=500,color=ink,font='DM')=>{
      ctx.fillStyle=color
      ctx.font=`${weight} ${size}px ${font}, sans-serif`
      ctx.fillText(value,x,y)
    }
    const glyph=(i,x,y)=>{
      ctx.save()
      ctx.translate(x,y)
      if (i===0) {
        rect(-18,-15,36,30,5,ink)
        ctx.strokeStyle=paper
        line([-10,-6],[-4,0],[-10,6])
        line([0,6],[9,6])
      } else if (i===1) {
        rect(-13,-17,26,34,3,paper)
        for(let j=-8;j<=8;j+=8) line([-7,j],[7,j])
      } else if (i===2) {
        rect(-16,-15,30,24,3,paper)
        rect(-10,-9,30,24,3,paper)
        line([-9,-2],[19,-2])
      } else {
        rect(-16,-16,32,32,5,paper)
        line([-8,-4],[8,-4]);line([-8,4],[8,4])
      }
      ctx.restore()
    }
    ctx.clearRect(0,0,620,400)
    ctx.save()
    ctx.lineWidth=2.3
    ctx.lineJoin=ctx.lineCap='round'
    ctx.strokeStyle=ink
    ctx.textBaseline='middle'
    ctx.translate(310,178)
    ctx.rotate(-.085)
    // A slim palette unfolds above two offset sheets, then reveals the result.
    const open=step(.03,.18)*(1-end)
    const height=78+open*171
    const y=-height/2
    for (const n of [2,1]) {
      const dy=n*10*open
      rect(-238+dy,y+dy,476,height,16,n===2?'#deddd0':'#ffb67d')
    }
    rect(-238,y+6,476,height,16,ink)
    rect(-238,y,476,height,16,paper)
    ctx.beginPath()
    ctx.roundRect(-237,y+1,474,height-2,15)
    ctx.clip()
    ctx.save()
    ctx.translate(0,y)
    ctx.globalAlpha=1-end
    ctx.beginPath();ctx.arc(-199,36,12,0,Math.PI*2);ctx.stroke()
    line([-190,45],[-181,54])
    const input=query.slice(0,typed)
    label(input,-160,40,28,500,ink,'Mono')
    const cursor=-157+ctx.measureText(input).width
    ctx.fillStyle='#c65413'
    ctx.fillRect(cursor,24,2.8,31)
    line([202,30],[202,45],[181,45])
    line([188,38],[181,45],[188,52])
    line([-238,78],[238,78])
    ctx.restore()
    ctx.save()
    ctx.translate(0,y+78)
    ctx.beginPath();ctx.rect(-237,1,474,172);ctx.clip()
    ctx.globalAlpha=reveal*(1-enter)*(1-end)
    ctx.translate(0,12*(1-reveal)-22*enter)
    rect(-224+4*press,13+3*press,448-8*press,68-6*press,10,orange)
    glyph(index,-187,47)
    label(result,-152,47,index===3?32:24,650)
    label(kind,84,47,18,500)
    if (other) {
      glyph(index,-187,122)
      label(other,-152,122,23,500,'#656559')
    } else label('150 − 30 = 120',-152,122,23,500,'#656559','Mono')
    ctx.restore()
    ctx.globalAlpha=enter*(1-end)
    ctx.translate(0,y+78+(1-enter)*20)
    if (index===0) {
      rect(-213,14,426,138,9,ink)
      label('Terminal',-190,40,20,500,paper)
      label('~  $',-190,92,25,500,orange,'Mono')
      rect(-117,78,13,26,1,paper,false)
    } else if (index===1) {
      rect(-200,15,400,177,7,'#fff',true)
      label('Design brief',-177,51,30,600,ink,'Source')
      rect(-176,83,102,64,4,orange)
      for(let j=0;j<4;j++) rect(-55,84+j*17,224-(j%3)*40,5,2,'#bab9aa',false)
    } else if (index===2) {
      rect(-209,17,378,116,6,'#e0dfd3')
      label('April',-192,42,19)
      rect(-159,43,365,135,7,paper)
      label('Budget · May',-136,77,24,650)
      for(let j=0;j<9;j++) rect(-134+j*36,167-[38,52,22,30,46,58,45,67,55][j],23,78,3,j===7?orange:'#d9d8c9')
    } else {
      rect(-143,42,75,75,38,orange)
      ctx.lineWidth=5
      line([-121,79],[-110,91],[-89,68])
      label('120 copied',-42,81,32,650)
    }
    ctx.restore()
  }

  class AeroDemo extends HTMLElement {
    connectedCallback() {
      const cast=this.getAttribute('product')==='cast'
      const name=cast?'AeroCast':'AeroGrid'
      const chapters=cast?castChapters:gridChapters
      const still=i=>cast?.52:[.38,.85,.47,.82][i]
      this.innerHTML = `<section class="showcase" aria-label="${name} demonstration">
        <div class="demo-heading"><h2>${name} in action</h2>
          <button class="playback" aria-label="Pause demonstration"></button></div>
        <div class="demo-stage">
          <canvas width="1240" height="800" aria-hidden="true"></canvas>
          <div class="demo-keys" aria-hidden="true"></div>
        </div>
        <div class="chapters">${chapters.map(([name,description],i)=>`
          <button aria-pressed="false"><span>0${i+1}</span>${name}
          <span class="chapter-line"></span></button>`).join('')}
          <p></p></div></section>`
      const canvas=this.querySelector('canvas')
      const ctx=canvas.getContext('2d')
      ctx.scale(2,2)
      const buffer=cast?null:canvas.cloneNode().getContext('2d')
      buffer?.scale(2,2)
      const controls=[...this.querySelectorAll('.chapters button')]
      const play=this.querySelector('.playback')
      const keys=this.querySelector('.demo-keys')
      const reduced=matchMedia('(prefers-reduced-motion: reduce)')
      let index=0, time=reduced.matches?.52:0, paused=reduced.matches
      let visible=false, frame=0, previous=0
      const render = () => {
        if (cast) drawCast(ctx,index,time)
        else if (index===2) drawAccordion(ctx,buffer,time)
        else draw(ctx,index,time)
        controls[index].style.setProperty('--progress',String(time))
        const key=chapters[index][time<(cast?.55:[.58,.48,.36,.49][index])?2:3]
        if (keys.textContent!==key) keys.textContent=key
      }
      const choose = (i,position) => {
        index=i
        time=position
        controls.forEach((item,k)=>item.setAttribute('aria-pressed',String(i===k)))
        this.querySelector('.chapters p').textContent=chapters[i][1]
        render()
      }
      const tick = now => {
        if (previous) time+=Math.min(70,now-previous)/6200
        previous=now
        if(time>=1) choose((index+1)%chapters.length,0)
        else render()
        frame=requestAnimationFrame(tick)
      }
      const sync = () => {
        cancelAnimationFrame(frame)
        previous=0
        play.setAttribute('aria-label',paused?'Play demonstration':'Pause demonstration')
        play.innerHTML=`<svg width="16" height="16" viewBox="0 0 16 16" fill="currentColor" aria-hidden="true"><path d="${paused?'M3 1 L15 8 3 15Z':'M3 2h3v12H3z M10 2h3v12h-3z'}"/></svg>`
        if (visible && !paused) frame=requestAnimationFrame(tick)
      }
      play.onclick=()=>{ paused=!paused;sync() }
      controls.forEach((button,i)=>button.onclick=()=>{
        choose(i,paused?still(i):0)
      })
      choose(0,time)
      if (cast) document.fonts.ready.then(()=>{if (this.isConnected) render()})
      sync()
      const observer=new IntersectionObserver(([entry])=>{
        if (!this.isConnected) return
        visible=entry.isIntersecting
        sync()
      })
      observer.observe(this)
      const onMotion = () => {
        paused=reduced.matches
        if(paused) choose(index,still(index))
        sync()
      }
      reduced.addEventListener('change',onMotion)
      this.stop=()=>{
        observer.disconnect()
        cancelAnimationFrame(frame)
        reduced.removeEventListener('change',onMotion)
      }
    }
    disconnectedCallback() { this.stop?.() }
  }
  customElements.define('aero-demo',AeroDemo)
}
