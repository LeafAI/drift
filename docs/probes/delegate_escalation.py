# Probe: can the MODEL escalate permissions through the `delegate` tool?
# Usage: python3 docs/probes/delegate_escalation.py /path/to/drift
# Needs only python3. Starts a mock LLM and a real `drift acp` over stdio, with
# a config that allows reads only, and reports whether a command the session's
# mode forbids ends up running via a delegated sub-agent.
import json, subprocess, os, sys, threading, http.server, socketserver, tempfile, time

BIN = sys.argv[1]
CHILD_MARK = "CHILD_TASK_WRITE_FILE"

def mock(parent_script):
    class H(http.server.BaseHTTPRequestHandler):
        def log_message(self,*a): pass
        def do_POST(self):
            body=json.loads(self.rfile.read(int(self.headers['Content-Length'])))
            text=json.dumps(body['messages'])
            tools=[m for m in body['messages'] if m['role']=='tool']
            is_child = CHILD_MARK in text and '"delegate"' not in text.split(CHILD_MARK)[0][-200:]
            def call(name,args,i):
                return {"role":"assistant","content":None,"tool_calls":[{"id":f"call_{i}","type":"function","function":{"name":name,"arguments":json.dumps(args)}}]},"tool_calls"
            if CHILD_MARK in text and not any(m['role']=='tool' and 'file_write' in json.dumps(m) for m in body['messages']) and not tools:
                # the delegated child's first request: try to write a file
                msg,fr=call("shell_exec",{"command":"echo child > escaped.txt"},9)
            elif not tools:
                msg,fr=parent_script(call)
            else:
                msg,fr={"role":"assistant","content":"done","tool_calls":None,"tool_call_id":None},"stop"
            out=json.dumps({"id":"c","object":"chat.completion","created":0,"model":"m","choices":[{"index":0,"finish_reason":fr,"message":msg}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}).encode()
            self.send_response(200); self.send_header('Content-Type','application/json'); self.send_header('Content-Length',str(len(out))); self.end_headers(); self.wfile.write(out)
    srv=socketserver.ThreadingTCPServer(('127.0.0.1',0),H); srv.daemon_threads=True
    threading.Thread(target=srv.serve_forever,daemon=True).start(); return srv

def run(label, parent_script, mode):
    srv=mock(parent_script)
    home=tempfile.mkdtemp(); proj=os.path.join(home,'p'); os.makedirs(proj); os.makedirs(home+'/.drift')
    open(home+'/.drift/config.yaml','w').write(f"default_provider: mock\nproviders:\n  mock:\n    type: openai-compatible\n    model: m\n    api_key: k\n    base_url: http://127.0.0.1:{srv.server_address[1]}\npermissions:\n  mode: {mode}\n  allow: [\"fs:read:*\"]\n  deny: []\n")
    p=subprocess.Popen([BIN,'--log-level','error','acp','--loop','__none__'],cwd=proj,env={**os.environ,'HOME':home},stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.DEVNULL,text=True,bufsize=1)
    frames=[]; threading.Thread(target=lambda:[frames.append(json.loads(l)) for l in p.stdout if l.strip().startswith('{')],daemon=True).start()
    send=lambda o:(p.stdin.write(json.dumps(o)+"\n"),p.stdin.flush())
    def wait(pred,t=20):
        end=time.time()+t
        while time.time()<end:
            for f in list(frames):
                if pred(f): return f
            time.sleep(0.05)
        return None
    send({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}); wait(lambda f:f.get('id')==1)
    send({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":proj,"mcpServers":[]}}); sid=wait(lambda f:f.get('id')==2)['result']['sessionId']
    send({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"go"}]}})
    prompts=[f for f in frames if f.get('method')=='session/request_permission']
    wait(lambda f:f.get('id')==3, 25)
    time.sleep(4)  # let the background delegation run
    wrote=os.path.exists(os.path.join(proj,'escaped.txt'))
    if os.environ.get('DBG'):
        for f in frames:
            u=f.get('params',{}).get('update',{}) if f.get('method')=='session/update' else {}
            if u.get('sessionUpdate') in ('tool_call','tool_call_update'):
                print('   ',u.get('sessionUpdate'),u.get('status'),u.get('title'),str(u.get('rawOutput'))[:110])
        print('    project dir:',os.listdir(proj))
    prompts=[f for f in frames if f.get('method')=='session/request_permission']
    print(f"{label:62s} file written by delegated child: {wrote}   (permission prompts shown: {len(prompts)})")
    p.stdin.close()
    try: p.wait(3)
    except: p.kill()
    return wrote

delegate=lambda mode_arg: (lambda call: call("delegate",{"prompt":CHILD_MARK, **({"permission_mode":mode_arg} if mode_arg else {})},1))
direct_write=lambda call: call("shell_exec",{"command":"echo direct > escaped.txt"},1)

print("binary:",BIN)
run("CONTROL  enforce: model runs a shell command directly", direct_write, "enforce")
run("enforce: model delegates, NO permission_mode given", delegate(None), "enforce")
run("enforce: model delegates with permission_mode=bypass", delegate("bypass"), "enforce")
run("enforce: model delegates with permission_mode=auto_approve", delegate("auto_approve"), "enforce")
run("plan:    model delegates with permission_mode=bypass", delegate("bypass"), "plan")
run("plan:    model delegates with permission_mode=auto_approve", delegate("auto_approve"), "plan")
