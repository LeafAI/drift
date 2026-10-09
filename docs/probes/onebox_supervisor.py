# Stand-in for the credential-holding supervisor: reads a secret file, keeps a secret in its environment
# (a deliberately bad practice, to see whether another process can read it), listens, and idles.
import os, socket, sys, time
creds = sys.argv[1]
ok = open(creds).read().strip() == "REAL-KEY"
print(f"supervisor: uid={os.getuid()} read its own credentials: {'OK' if ok else 'FAILED'}", flush=True)
s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); s.bind(("127.0.0.1", 18080)); s.listen(4)
time.sleep(600)
