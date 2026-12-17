// Test-only additions to nvr-input.cfg.js, inside nvrInput().
const lab = new Map();
const which = b => [...lab].find(([,w]) => w.gBrowser.selectedBrowser === b)?.[0];
Services.mm.addMessageListener("LabReport", msg => {
  send({t:"report", owner:which(msg.target), ...msg.data});
});
const frameScript = function() {
  addMessageListener("LabRead", msg => {
    try {
      const d = content.document, q = s => d.querySelector(s);
      const a=msg.data.action, input=q("input");
      if(a==="scroll")content.scrollTo({top:msg.data.y,behavior:"instant"});
      if(a==="focus")input.focus({preventScroll:true});
      if(a==="hit"){
        const el=d.elementFromPoint(205,40);
        if(el!==q("button"))throw Error("wrong hit target");
        el.click();
      }
      if(a==="mouse"){
        const u=content.windowUtils;
        for(const t of ["mousemove","mousedown","mouseup"])u.jugglerSendMouseEvent(t,205,40,0,1,0,false,0,content.MouseEvent.MOZ_SOURCE_MOUSE,true,false,t==="mousedown"?1:0,u.DEFAULT_MOUSE_POINTER_ID,false);
      }
      if(a==="semantic"){
        q("button").click();
        input.editor.insertText(msg.data.text);
      }
      if(a==="tip"||a==="key"){
        const tip=Components.classes["@mozilla.org/text-input-processor;1"].createInstance(Components.interfaces.nsITextInputProcessor);
        if(!(a==="key" ? tip.beginInputTransactionForTests(content) : tip.beginInputTransaction(content, () => true)))throw Error("tip busy");
        if(a==="tip")tip.commitCompositionWith(msg.data.text);
        else {
          let k=new content.KeyboardEvent("",{key:msg.data.text,code:"Key"+msg.data.text.toUpperCase()});
          tip.keydown(k,0);tip.keyup(k,0);
        }
      }
      if(a==="reset"){input.value="";q("output").textContent="";q("button").textContent="0";}
      if(a==="download")q("a").click();
      if(a==="pause")q("video").pause();
      if(a==="play")q("video").play();
      if(a==="paint")d.body.style.background=msg.data.text;
      sendAsyncMessage("LabReport", {id:msg.data.id, page:d.title,
        active:d.hasFocus(), visibility:d.visibilityState,
        field:q("input")?.value, clicked:q("button")?.textContent,
        events:q("output")?.textContent, y:content.scrollY,
        video:q("video")?.currentTime, frame:q("iframe")?.src});
    } catch(e) {sendAsyncMessage("LabReport",{id:msg.data.id,error:String(e)});}
  });
};
Services.mm.loadFrameScript("data:application/javascript," +
  encodeURIComponent("(" + frameScript.toString() + ")()"), true);
async function labCall(m) {
  const reply = data => send({t:"lab",id:m.id,...data});
  try {
    if(m.op==="init") lab.set("A",browserWindow());
    if(m.op==="new") {
      const w=lab.get("A").OpenBrowserWindow();
      lab.set(m.ws,w);
      await new Promise(resolve=>{
        const obs = subject=>{
          if(subject!==w) return;
          Services.obs.removeObserver(obs,"browser-delayed-startup-finished");
          resolve();
        };
        Services.obs.addObserver(obs,"browser-delayed-startup-finished");
      });
    }
    const w=lab.get(m.ws), b=w.gBrowser.selectedBrowser, r=b.getBoundingClientRect();
    const info={owner:which(b),bc:b.browsingContext.id,url:b.currentURI.spec,
      dims:[r.left,r.top,r.width,r.height],focused:w.document.hasFocus()};
    if(m.op==="watch"){
      hookWindow(w);
    }
    if(m.op==="menu"){
      const menu=w.document.getElementById("contentAreaContextMenu");
      if(m.close)menu.hidePopup();
      else handle({t:"md",x:r.left+400,y:r.top+200,b:2,c:1,bs:2},w);
    }
    if(m.op==="read") return b.messageManager.sendAsyncMessage("LabRead",m);
    if(m.op==="shot") {
      const start=Date.now();
      const bitmap=await b.browsingContext.currentWindowGlobal.drawSnapshot(null,1,"rgb(255,255,255)");
      const c=w.document.createElementNS("http://www.w3.org/1999/xhtml","canvas");
      c.width=bitmap.width;c.height=bitmap.height;
      c.getContext("2d").drawImage(bitmap,0,0);bitmap.close();
      const png=c.toDataURL().split(",")[1];
      for(let i=0;i<png.length;i+=4096) send({t:"part",id:m.id,p:png.slice(i,i+4096)});
      return reply({...info,ms:Date.now()-start});
    }
    if(m.op==="click") {
      for(const t of ["md","mu"]) handle({t,x:r.left+m.x,y:r.top+m.y,b:0,c:1,bs:t==="md"?1:0},w);
    }
    if(m.op==="input") handle(m.data,w);
    reply(info);
  } catch(e) {reply({error:String(e),stack:e.stack?.slice(0,300)});}
}
