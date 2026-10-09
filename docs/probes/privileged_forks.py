import os, time
kids = []
for _ in range(100):
    try:
        pid = os.fork()
        if pid == 0:
            time.sleep(4); os._exit(0)
        kids.append(pid)
    except OSError as e:
        print(f"stopped after {len(kids)} children: {e.strerror}"); break
else:
    print("started all 100")
