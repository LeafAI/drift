import time
t = time.time(); c = time.process_time()
while time.time() - t < 3: pass
print("cpu share over 3s:", round((time.process_time() - c) / (time.time() - t), 2))
