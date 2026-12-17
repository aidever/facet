"""Continuous native viewer integration. Pixel captures are test assertions only."""
import json, os, socket, ssl, subprocess, sys, tempfile, threading, time
from pathlib import Path
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from PIL import ImageGrab

class Site(BaseHTTPRequestHandler):
    def log_message(self,*args): pass
    def do_GET(self):
        if self.path in ["/A.wav","/B.wav"]:
            from media_audio import tone
            data=tone(440 if self.path=="/A.wav" else 880)
            self.send_response(200);self.send_header("Content-Type","audio/wav");self.send_header("Content-Length",str(len(data)));self.end_headers();self.wfile.write(data);return
        if self.path in self.server.clips:
            data = self.server.clips[self.path]
            self.send_response(200); self.send_header('Content-Type','video/webm');self.send_header('Content-Length',str(len(data)));self.end_headers();self.wfile.write(data);return
        color = 'red' if self.path == '/A' else 'blue'
        noise = ''
        if self.path == '/B' and os.getenv('FACET_TEST_NOISE') == '1':
            noise = '''<canvas id="noise" width=300 height=300 style="position:fixed;right:100px;bottom:0"></canvas>
            <script>
            const ctx = document.getElementById('noise').getContext('2d');
            const pixels = ctx.createImageData(300,300);
            const anim = setInterval(() => {
                for(let i=0;i<pixels.data.length;i+=4){
                    pixels.data[i]=Math.random()*256;
                    pixels.data[i+1]=Math.random()*256;
                    pixels.data[i+2]=Math.random()*256;
                    pixels.data[i+3]=255;
                }
                ctx.putImageData(pixels,0,0);
            },160);
            addEventListener("keydown", e => {
                if (e.key === "F8") {
                    clearInterval(anim);
                    document.getElementById("noise").remove();
                }
            });
            </script>'''
        if os.getenv("FACET_TEST_OVERSIZE") == "1":
            noise = noise.replace("width=300 height=300", "width=650 height=360").replace(
                "createImageData(300,300)", "createImageData(650,360)")
        if os.getenv("FACET_TEST_AUDIO"):
            noise+=f"""<audio id="tone" src="{self.path}.wav" loop></audio>
              <button onclick="document.getElementById('tone').play()">Play tone</button>"""
        data = f'''<!doctype html><meta charset=utf-8><title>{self.path}</title>
        <body style="margin:0;background:{color}"><video autoplay muted loop width=120 height=60 style="position:fixed;left:0;bottom:0" src="/clip{'A' if self.path=='/A' else 'B'}.webm"></video><input id="input" autofocus><button onclick="document.title=input.value">Save</button>
        <script>addEventListener("keydown",e=>{{if(e.key==="F8")document.title="native-rebound"}})</script>
        <script>document.querySelector("input").addEventListener("compositionupdate",e=>document.title="composing:"+e.data)</script>
        <div draggable="true" ondragstart="event.dataTransfer.setData('text/plain','scoped')" style="position:absolute;left:40px;top:100px;width:100px;height:50px">move</div>
        <div ondragover="event.preventDefault()" ondrop="event.preventDefault();document.title='dropped:'+event.dataTransfer.getData('text/plain')" style="position:absolute;left:240px;top:100px;width:100px;height:50px">target</div>
        <canvas width=80 height=80 style="position:fixed;right:0;bottom:0"></canvas>
        <script>let n=0;setInterval(()=>{{let c=document.querySelector('canvas').getContext('2d');c.fillStyle=(++n%2)?'white':'lime';c.fillRect(0,0,80,80)}},160)</script>{noise}'''.encode()
        self.send_response(200);self.send_header('Content-Length',str(len(data)));self.end_headers();self.wfile.write(data)

def main(server,browser,client):
    children=[]
    site=ThreadingHTTPServer(('127.0.0.1',0),Site);threading.Thread(target=site.serve_forever,daemon=True).start()
    with tempfile.TemporaryDirectory(prefix='facet-realtime-') as temp:
        root=Path(temp)
        site.clips={}
        for key,color in [('A','yellow'),('B','magenta')]:
            clip=root/f'clip{key}.webm'
            subprocess.run(['ffmpeg','-v','error','-f','lavfi','-i',f'color=c={color}:s=120x60:r=10:d=1',
                            '-vf',"drawbox=x=64:y=0:w=56:h=60:color=black:t=fill:enable='gte(t,0.5)'",
                            '-c:v','libvpx',str(clip)],check=True)
            site.clips[f'/clip{key}.webm']=clip.read_bytes()
        def spawn(args,name,env=None,**kwargs):
            log=open(root/(name+'.log'),'w');p=subprocess.Popen(args,stdout=log,stderr=log,env=env,**kwargs);children.append(p);return p
        def connect(role,token,**extra):
            ctx=ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT);ctx.check_hostname=False;ctx.verify_mode=ssl.CERT_NONE
            c=ctx.wrap_socket(socket.create_connection(('127.0.0.1',port),timeout=20),server_hostname='localhost')
            c.sendall((json.dumps(dict(v=2,role=role,token=token,**extra))+'\n').encode());return c
        try:
            with socket.socket() as s:s.bind(('127.0.0.1',0));port=s.getsockname()[1]
            spawn([server,'--workspaces','--state',temp,'--browser',browser,'--listen',f'127.0.0.1:{port}','--public-host','127.0.0.1','--width','1000','--height','800','about:blank'],'server',dict(os.environ,XDG_RUNTIME_DIR=temp))
            for _ in range(180):
                if (root/'token').exists() and 'input link up' in (root/'server.log').read_text():break
                time.sleep(.2)
            ctrl=connect('control',(root/'token').read_text().strip());reader=ctrl.makefile('rb')
            def rpc(t,**kw):
                ctrl.sendall((json.dumps(dict(t=t,id=1,**kw))+'\n').encode());r=json.loads(reader.readline());assert not r.get('error'),r;return r
            def ws(op,**kw):
                # A composition update can invalidate an in-flight observation.
                # Read again at the same epoch. Never repeat an input or action.
                for attempt in range(3):
                    try:
                        return rpc('workspace',profile='default',body=dict(op=op,**kw))
                    except AssertionError as exc:
                        reply=exc.args[0] if exc.args else None
                        if (op!='observe' or attempt==2 or not isinstance(reply,dict)
                                or reply.get('error')!='STALE_VIEW'):
                            raise
                        print(json.dumps(dict(stale_observe_retry=attempt+1)),flush=True)
                        time.sleep(.05)
            for _ in range(100):
                try:
                    a=ws('create',url=f'http://127.0.0.1:{site.server_port}/A');break
                except AssertionError as e:
                    if 'BROWSER_STARTING' not in str(e):raise
                    time.sleep(.2)
            b=ws('create',url=f'http://127.0.0.1:{site.server_port}/B')
            spaces=[dict(ws=x['ws'],epoch=x['epoch']) for x in [a,b]]
            for scope in spaces:
                for _ in range(100):
                    try:ws('stream_info',**scope);break
                    except AssertionError:time.sleep(.1)
                else:raise AssertionError('Native pipeline mapping never became ready')
            links=[]
            for i,scope in enumerate(spaces):
                token=rpc('create_token',name=f'viewer-{i}',access='use',profile='default',workspace=scope['ws'],ttl_sec=120)['token'];links.append(token['link'])
            displays=[]
            for i,link in enumerate(links):
                with tempfile.TemporaryFile() as display_file:
                    fd=display_file.fileno()
                    xvfb=spawn(['Xvfb','-displayfd',str(fd),'-screen','0','1000x800x24','-nolisten','tcp'],
                               f'xvfb{i}',pass_fds=(fd,))
                    for _ in range(100):
                        number=os.pread(fd,32,0)
                        if number.endswith(b'\n'):break
                        if xvfb.poll() is not None:raise RuntimeError('Xvfb exited during startup')
                        time.sleep(.05)
                    else:raise TimeoutError('Xvfb did not publish a display')
                    display=f':{int(number)}'
                    displays.append(display)
                spawn([client,link,'--width','1000','--height','800','--set','fullscreen=yes','--set','hidpi=no','--set','audio=no','--set','clipboard=no'],f'client{i}',dict(os.environ,DISPLAY=display,XDG_CACHE_HOME=temp+'/cache'))
            expected=[(255,0,0),(0,0,255)]
            for i in range(2):
                for _ in range(150):
                    image=ImageGrab.grab(xdisplay=displays[i]);pixel=image.getpixel((400,400))[:3]
                    if pixel==expected[i]:break
                    time.sleep(.1)
                else:raise AssertionError(f'workspace {i} pixel {pixel}, expected {expected[i]}')
                image.save(root/f'viewer{i}.png')
            def pss_tree(pid):
                pending=[pid];total=0
                while pending:
                    current=pending.pop()
                    try:
                        status=Path(f'/proc/{current}/smaps_rollup').read_text()
                        total+=int(next(line.split()[1] for line in status.splitlines() if line.startswith('Pss:')))
                        for proc in Path('/proc').iterdir():
                            if proc.name.isdigit():
                                try:
                                    stat=(proc/'stat').read_text();tail=stat[stat.rfind(')')+2:].split()
                                    if int(tail[1])==current:pending.append(int(proc.name))
                                except (OSError,ValueError):pass
                    except (OSError,StopIteration):pass
                return round(total/1024,1)
            memory={'browser_server_tree_pss_mib':pss_tree(children[0].pid),
                    'each_native_viewer_with_xvfb_pss_mib':[round(pss_tree(children[1+i*2].pid)+pss_tree(children[2+i*2].pid),1) for i in range(2)]}
            def raw(scope,link):return connect('input',link.split('://',1)[1].split('@',1)[0],profile='default',workspace=scope['ws'])
            def event(sock,**kw):sock.sendall((json.dumps(kw)+'\n').encode())
            def type_into(i,scope,link,text):
                c=raw(scope,link)
                snap=ws('observe',**scope)
                bounds=next(n['bounds'] for n in snap['nodes'] if n['role']=='textbox')
                image=ImageGrab.grab(xdisplay=displays[i])
                offset=next(y for y in range(400) if image.getpixel((400,y))[:3]==expected[i])
                if i==0 and text.startswith('Human'):
                    event(c,t='md',x=65,y=offset+120,b=0,c=1,m=0,bs=1)
                    for pos in [70,95,110,160,220,260,280]:
                        event(c,t='mm',x=pos,y=offset+120,b=0,c=1,m=0,bs=1)
                        time.sleep(.06)
                    event(c,t='mu',x=280,y=offset+120,b=0,c=1,m=0,bs=0)
                    time.sleep(.25)
                    assert ws('observe',**scope)['title'].startswith('dropped:scoped'),ws('observe',**scope)['title']
                    assert ws('observe',**spaces[1])['title']=='/B'
                x,y,w,h=bounds
                event(c,t='md',x=x+w/2,y=offset+y+h/2,b=0,c=1,m=0)
                event(c,t='mu',x=x+w/2,y=offset+y+h/2,b=0,c=1,m=0)
                time.sleep(.2)
                if text.startswith('Human'):
                    event(c,t='preedit',s='zhong',caret=5)
                    for _ in range(30):
                        if ws('observe',**scope)['title']=='composing:zhong':break
                        time.sleep(.1)
                    else:raise AssertionError('missing native compositionupdate')
                    event(c,t='preedit',s='',caret=0)
                event(c,t='text',s=text);time.sleep(.2)
                snap=ws('observe',**scope);save=next(n['ref'] for n in snap['nodes'] if n['name']=='Save')
                ws('act',**scope,kind='click',rev=snap['rev'],ref=save)
                assert ws('observe',**scope)['title'].endswith(text)
                return c
            inputs=[]
            for i,scope in enumerate(spaces):inputs.append(type_into(i,scope,links[i],f'Human {i} 中文'))
            if os.getenv('FACET_TEST_AUDIO'):
                from media_audio import verify
                verify(connect,ws,spaces,links)
            assigned=ws('assign',**spaces[0],key='test-agent',origin=f'http://127.0.0.1:{site.server_port}')
            def wait_rebind(count):
                for _ in range(60):
                    log=(root/'client0.log').read_text()
                    assert 'disconnected:' not in log, 'handoff interrupted view'
                    access = 'access: view' if count == 1 else 'access: use'
                    if log.count('workspace input rebound')>=count and access in log:return
                    time.sleep(.05)
                raise AssertionError(('input rebind timed out',count))
            wait_rebind(1)
            inputs[0].settimeout(2)
            assert inputs[0].recv(1)==b'', 'control handoff must close stale human input socket'
            owned=dict(ws=spaces[0]['ws'],epoch=assigned['epoch'])
            denied=raw(owned,links[0]);event(denied,t='text',s='MUST NOT TYPE');time.sleep(.2);denied.close()
            assert ws('observe',**owned)['title']=='Human 0 中文'
            if os.getenv('FACET_TEST_CPU') == '1':
                from cpu_pressure import verify as verify_cpu
                verify_cpu(ws,owned,spaces[1])
            def verify_pool(first, expected):
                if os.getenv('FACET_TEST_POOL') != '1':return
                for _ in range(60):
                    pair=[ws('stream_info',**scope)['replay'] for scope in (first,spaces[1])]
                    targets=[r['target_bytes'] for r in pair]
                    if targets==[k*1024 for k in expected]:
                        print(json.dumps(dict(pool_kib=expected,viewers=[r['viewers'] for r in pair])),flush=True)
                        return
                    time.sleep(.1)
                raise AssertionError(('pool allocation', expected, pair))
            verify_pool(owned,[384,704])
            takeover=ws('takeover',**owned)
            spaces[0]=dict(ws=spaces[0]['ws'],epoch=takeover['epoch'])
            wait_rebind(2)
            verify_pool(spaces[0],[544,544])
            # Exercise the actual viewer socket after takeover, independently of raw().
            import ctypes as ct
            x11=ct.CDLL('libX11.so.6')
            xt=ct.CDLL('libXtst.so.6')
            x11.XOpenDisplay.restype=ct.c_void_p
            display=ct.c_void_p(x11.XOpenDisplay(displays[0].encode()))
            assert display.value
            try:
                code=x11.XKeysymToKeycode(display,0xffc5) # XK_F8
                assert code
                for down in (1,0):
                    assert xt.XTestFakeKeyEvent(display,code,down,ct.c_ulong(0))
                x11.XSync(display,0)
            finally:
                x11.XCloseDisplay(display)
            for _ in range(40):
                try:
                    if ws('observe',**spaces[0])['title']=='native-rebound':break
                except AssertionError as error:
                    if error.args[0].get('error')!='STALE_VIEW':raise
                time.sleep(.1)
            else:raise AssertionError('viewer key did not reach page after takeover')
            type_into(0,spaces[0],links[0],' takeover').close()
            assert ws('observe',**spaces[1])['title']=='Human 1 中文'
            for c in inputs:c.close()
            # Both streams must keep updating after initial replay, without observe/capture calls.
            def verify_noise():
                samples=set()
                for _ in range(40):
                    pic=ImageGrab.grab(xdisplay=displays[1])
                    # Interior of the stress canvas, separate from the video and blink indicator.
                    crop=pic.crop((710,580,742,612)).convert("RGB")
                    if all(hi-lo>80 for lo,hi in crop.getextrema()):
                        samples.add(crop.tobytes())
                    if len(samples)>=3:return
                    time.sleep(.1)
                raise AssertionError(('large canvas stopped updating',len(samples)))
            stress=os.getenv('FACET_TEST_NOISE') == '1'
            seen=[set(),set()]
            for _ in range(30):
                for i in range(2):seen[i].add(ImageGrab.grab(xdisplay=displays[i]).getpixel((970,770))[:3])
                time.sleep(.08)
            assert all(len(p)>1 for p in seen),seen
            for i, expected_video in enumerate([(255,255,0),(255,0,255)]):
                pixel=ImageGrab.grab(xdisplay=displays[i]).getpixel((30,770))[:3]
                assert all(abs(x-y)<15 for x,y in zip(pixel,expected_video)),('video scoped incorrectly',i,pixel)
            popup_input=raw(spaces[0],links[0])
            event(popup_input,t='md',x=400,y=400,b=2,c=1,m=0)
            event(popup_input,t='mu',x=400,y=400,b=2,c=1,m=0)
            for _ in range(60):
                region=ImageGrab.grab(xdisplay=displays[0]).crop((410,410,600,500))
                if sum(p[:3] != expected[0] for p in region.getdata())>200:break
                time.sleep(.1)
            else:raise AssertionError(('Native popup surface was not routed to its workspace',ws('stream_info',**spaces[0])))
            assert ImageGrab.grab(xdisplay=displays[1]).getpixel((400,400))[:3]==expected[1]
            event(popup_input,t='kd',key='Escape',code='Escape',m=0)
            event(popup_input,t='ku',key='Escape',code='Escape',m=0)
            popup_input.close()
            # Force churn after disconnect and verify the current page survives.
            if stress:verify_noise()
            status=ws('stream_info',**spaces[1])
            assert status["video"]["encoders"]>=1,status["video"]
            before=status['replay']
            if stress:
                assert before['forced']>0 and before['viewers']==1, before
                assert 'disconnected:' not in (root/'client1.log').read_text(), 'live viewer was disconnected'
            previous_title=ws('observe',**spaces[1])['title']
            def disconnects(name):
                return (root/(name+'.log')).read_text().count('disconnected:')
            prior_disconnects=disconnects('client0')
            children[-1].terminate();children[-1].wait(10)
            verify_pool(spaces[0],[832,256])
            hard = os.getenv('FACET_TEST_HARD_LIMIT') == '1'
            if hard or os.getenv('FACET_WORKSPACE_CHECKPOINT_KIB'):
                for _ in range(50):
                    offline=ws("stream_info",**spaces[1])["replay"]
                    if offline["viewers"]==0:break
                    time.sleep(.1)
                else:raise AssertionError(("viewer still attached",offline))
                live_colors=set()
                for _ in range(120):
                    after=ws('stream_info',**spaces[1])['replay']
                    live_colors.add(ImageGrab.grab(xdisplay=displays[0]).getpixel((970,770))[:3])
                    moving=any(min(c)>240 for c in live_colors) and any(r<15 and g>240 and b<15 for r,g,b in live_colors)
                    if (after['viewers']==0 and after['checkpoints']>=offline['checkpoints']+2
                            and (not hard or after['forced']>offline['forced']) and moving):
                        break
                    time.sleep(.2)
                else:raise AssertionError(('offline rebuild or sibling animation stalled',before,after,live_colors))
                assert ws("stream_info",**spaces[1])["video"]["encoders"]==0
                assert ws("stream_info",**spaces[0])["video"]["encoders"]>=1
                if os.getenv("FACET_TEST_OVERSIZE") == "1":
                    for snapshot in (before, after):
                        assert snapshot["baseline_bytes"] > 128 * 1024, snapshot
                        assert 0 < snapshot["reserve_bytes"] <= 512 * 1024, snapshot
                assert before['generation']==after['generation']
                assert ws('observe',**spaces[1])['title']==previous_title
                assert (root/'server.log').read_text().count('browser run ')==1
                assert ImageGrab.grab(xdisplay=displays[0]).getpixel((400,400))[:3]==expected[0]
                print(json.dumps({'before':before,'detached':offline,'offline':after}),flush=True)
            spawn([client,links[1],'--width','1000','--height','800','--set','fullscreen=yes','--set','audio=no'], 'late-client',dict(os.environ,DISPLAY=displays[1],XDG_CACHE_HOME=temp+'/cache'))
            for _ in range(100):
                if ImageGrab.grab(xdisplay=displays[1]).getpixel((400,400))[:3]==expected[1]:break
                time.sleep(.1)
            else:raise AssertionError('Late join failed')
            verify_pool(spaces[0],[544,544])
            if hard:
                joined=ws('stream_info',**spaces[1])['replay']
                assert joined['viewers']==1 and joined['generation']==before['generation'],joined
                for _ in range(120):
                    live=ws('stream_info',**spaces[1])['replay']
                    assert live['viewers']==1 and live['generation']==joined['generation'],live
                    if live['forced']>joined['forced']:
                        break
                    time.sleep(.2)
                else:raise AssertionError(('no live forced checkpoint',joined,live))
                print(json.dumps({'joined':joined,'live':live}),flush=True)
            # A stale Xvfb framebuffer cannot satisfy a moving-canvas assertion.
            def magenta(rgb):
                r,g,b=rgb
                return r>235 and b>235 and g<20
            late_colors=set()
            video_states=[]
            for _ in range(80):
                pic=ImageGrab.grab(xdisplay=displays[1])
                late_colors.add(pic.getpixel((970,770))[:3])
                video=pic.getpixel((30,770))[:3]
                marker=pic.getpixel((90,770))[:3]
                # Only count transitions while the fixed half identifies workspace B.
                if magenta(video) and (max(marker)<20 or magenta(marker)):
                    state='magenta' if magenta(marker) else 'black'
                    if not video_states or video_states[-1]!=state:
                        video_states.append(state)
                moving=all(any(max(abs(x-y) for x,y in zip(sample,color))<=4
                               for sample in late_colors) for color in [(255,255,255),(0,255,0)])
                if moving and len(video_states)>=3:break
                time.sleep(.1)
            else:raise AssertionError(('late join did not resume canvas and video',late_colors,video,marker,video_states))
            print(json.dumps(dict(late_video_states=video_states)),flush=True)
            assert ws('observe',**spaces[1])['title']==previous_title
            if hard:
                assert (root/'server.log').read_text().count('browser run ')==1
                sibling_disconnects=disconnects('client0')-prior_disconnects
                print(json.dumps(dict(before_detach_disconnects=prior_disconnects,
                                      sibling_new_disconnects=sibling_disconnects,
                                      late_disconnects=disconnects('late-client'))),flush=True)
                assert prior_disconnects==0 and sibling_disconnects==0 and disconnects('late-client')==0
                assert ImageGrab.grab(xdisplay=displays[0]).getpixel((400,400))[:3]==expected[0]
            if stress:
                verify_noise()
                assert 'disconnected:' not in (root/'late-client.log').read_text()
            if os.getenv("FACET_TEST_OVERSIZE") == "1":
                assert stress and hard
                with raw(spaces[1], links[1]) as keyboard:
                    event(keyboard, t="kd", key="F8", code="F8", m=0)
                    event(keyboard, t="ku", key="F8", code="F8", m=0)
                    for _ in range(120):
                        released = ws("stream_info", **spaces[1])["replay"]
                        assert released["generation"] == before["generation"]
                        assert released["viewers"] == 1
                        if (not released["reserve_bytes"] and released["baseline_bytes"] <= 128*1024
                                and released["checkpoints"] > live["checkpoints"]
                                and ImageGrab.grab(xdisplay=displays[1]).getpixel((720,590))[:3] == expected[1]):
                            break
                        time.sleep(.2)
                    else:
                        raise AssertionError(("reserve still held after canvas removal", released))
                assert ws("observe", **spaces[1])["title"] == "native-rebound"
                assert disconnects("late-client") == disconnects("client0") == 0
                print(json.dumps({"released": released}), flush=True)
            print(json.dumps({'ok':True,'noise_verified':stress,'two_exact_workspace_streams':True,'continuous_canvas_updates':[len(x) for x in seen],'late_join':True,'scoped_video_planes':True,'epoch_guarded_native_input':True,'native_input_rebound':True,'ime_preedit':True,'dom_drag':True,'scoped_native_popup':True,'human_capture_calls':0,'fixture_memory':memory}))
        except Exception:
            for name in ['server','client0','client1','late-client']:
                p=root/(name+'.log')
                if p.exists():print(name, '\n'.join(x for x in p.read_text(errors='replace').splitlines() if 'facet://' not in x)[-3000:],file=sys.stderr)
            raise
        finally:
            for child in reversed(children):
                if child.poll() is None:
                    child.terminate()
                    try:child.wait(10)
                    except subprocess.TimeoutExpired:child.kill();child.wait()
            site.shutdown()
if __name__=='__main__':main(*sys.argv[1:4])
