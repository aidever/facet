"""Verify isolated 440 and 880 Hz media after wire-level Opus decoding."""
import ctypes as c
import io, math, threading, time, wave
from array import array

def tone(hz):
    out=io.BytesIO()
    with wave.open(out,"wb") as f:
        f.setparams((1,2,48000,0,'NONE','not compressed'))
        f.writeframes(array('h',(round(15000*math.sin(i*2*math.pi*hz/48000)) for i in range(144000))).tobytes())
    return out.getvalue()

def verify(connect,ws,spaces,links):
    lib=c.CDLL("libopus.so.0")
    lib.opus_decoder_create.restype=c.c_void_p
    readers=[]
    def listen(scope,link,output):
        token=link.split('://',1)[1].split('@',1)[0]
        sock=connect("view",token,profile="default",workspace=scope["ws"])
        readers.append(sock)
        def read():
            z=c.CDLL("libzstd.so.1")
            z.ZSTD_createDStream.restype=c.c_void_p
            d=c.c_void_p(z.ZSTD_createDStream())
            class Buffer(c.Structure):
                _fields_=[("ptr",c.c_void_p),("size",c.c_size_t),("pos",c.c_size_t)]
            dest=c.create_string_buffer(131072)
            dec=c.c_void_p(lib.opus_decoder_create(48000,2,None))
            buf=(c.c_int16*1920)()
            pending=bytearray()
            first=True
            try:
                while data:=sock.recv(65536):
                    src=c.create_string_buffer(data)
                    inp=Buffer(c.addressof(src),len(data),0)
                    while True:
                        out=Buffer(c.addressof(dest),len(dest),0)
                        code=z.ZSTD_decompressStream(d,c.byref(out),c.byref(inp))
                        assert code>=0
                        pending.extend(dest.raw[:out.pos])
                        if inp.pos==len(data) and out.pos<len(dest):break
                    if first:
                        if len(pending)<8:continue
                        assert pending[:8]==b"WRNVR\0\0\x03"
                        del pending[:8]
                        first=False
                    while len(pending)>=5:
                        end=5+int.from_bytes(pending[1:5],"little")
                        if end>len(pending):break
                        if pending[0]==2:
                            n=lib.opus_decode(dec,bytes(pending[5:end]),end-5,buf,960,0)
                            assert n==960,n
                            output.extend(buf[:n*2:2])
                        del pending[:end]
            except OSError:pass
            finally:
                lib.opus_decoder_destroy(dec)
                z.ZSTD_freeDStream(d)
        threading.Thread(target=read,daemon=True).start()
    samples=[[],[]]
    try:
        for i,scope in enumerate(spaces):
            listen(scope,links[i],samples[i])
            snap=ws("observe",**scope)
            play=next(n for n in snap["nodes"] if n["name"]=="Play tone")
            ws("act",**scope,rev=snap["rev"],kind="click",ref=play["ref"])
        time.sleep(.8)
        for scope in spaces:
            assert ws("media_audio",**scope,enabled=True)["audio"]
        for _ in range(75):
            if min(map(len,samples))>=24000:break
            time.sleep(.1)
        print("audio samples",list(map(len,samples)),flush=True)
        print("frame counts",[(x["audio"],x["audio_frames"]) for x in ws("list")["spaces"]],flush=True)
        for i,scope in enumerate(spaces):
            assert not ws("media_audio",**scope,enabled=False)["audio"]
            data=samples[i][-24000:]
            assert len(data)==24000
            def magnitude(hz):
                a=2*math.pi*hz/48000
                return math.hypot(sum(v*math.cos(a*k) for k,v in enumerate(data)),
                                  sum(v*math.sin(a*k) for k,v in enumerate(data)))/len(data)
            own,other=magnitude((440,880)[i]),magnitude((880,440)[i])
            print("tone",i,round(own),round(other),flush=True)
            assert own>500 and own>other*10
    finally:
        for sock in readers:
            try:sock.shutdown(2)
            except OSError:pass
            sock.close()
