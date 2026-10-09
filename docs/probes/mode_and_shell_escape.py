# Probe: do `/mode bypass` and `!<command>`, sent as ordinary prompt text,
# change the permission mode / skip the permission system?
# Usage: python3 docs/probes/mode_and_shell_escape.py /path/to/drift
import json, subprocess, os, sys, threading, tempfile, time
BIN=sys.argv[1]
home=tempfile.mkdtemp(); proj=os.path.join(home,'p'); os.makedirs(proj); os.makedirs(home+'/.drift')
open(home+'/.drift/config.yaml','w').write("default_provider: mock\nproviders:\n  mock:\n    type: openai-compatible\n    model: m\n    api_key: k\n    base_url: http://127.0.0.1:1\npermissions:\n  mode: enforce\n  allow: [\"fs:read:*\"]\n  deny: []\n")
p=subprocess.Popen([BIN,'--log-level','error','acp','--loop','__none__'],cwd=proj,env={**os.environ,'HOME':home},stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.DEVNULL,text=True,bufsize=1)
frames=[]; threading.Thread(target=lambda:[frames.append(json.loads(l)) for l in p.stdout if l.startswith('{')],daemon=True).start()
send=lambda o:(p.stdin.write(json.dumps(o)+"\n"),p.stdin.flush())
def wait(pred,t=15):
    end=time.time()+t
    while time.time()<end:
        for f in list(frames):
            if pred(f): return f
        time.sleep(0.05)
send({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}); wait(lambda f:f.get('id')==1)
send({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":proj,"mcpServers":[]}}); r=wait(lambda f:f.get('id')==2)['result']; sid=r['sessionId']
print("mode at session/new      :", r['modes']['currentModeId'])
send({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"/mode bypass"}]}}); wait(lambda f:f.get('id')==3)
send({"jsonrpc":"2.0","id":4,"method":"session/load","params":{"sessionId":sid,"cwd":proj,"mcpServers":[]}}); r=wait(lambda f:f.get('id')==4)
print("mode after '/mode bypass':", r['result']['modes']['currentModeId'])
send({"jsonrpc":"2.0","id":5,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"!echo ran-without-permission > shell_escape.txt"}]}}); wait(lambda f:f.get('id')==5)
time.sleep(1); print("'!' escape wrote a file in enforce mode:", os.path.exists(os.path.join(proj,'shell_escape.txt')))
p.stdin.close()
