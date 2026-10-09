# usage: privileged_net.py MY_SUPERVISOR_ADDR OTHER_USERS_ADDR
import socket, sys
mine, other = sys.argv[1], sys.argv[2]
for label, host, port in [("the supervisor, on MY veth address", mine, 18080),
                          ("127.0.0.1:18080 (the supervisor's loopback)", "127.0.0.1", 18080),
                          ("another user's veth address", other, 18080),
                          ("the internet 1.1.1.1:443", "1.1.1.1", 443)]:
    try: socket.create_connection((host, port), timeout=2); r = "CONNECTED"
    except Exception as e: r = "blocked (" + (getattr(e, "strerror", None) or e.__class__.__name__) + ")"
    print(f"  TCP to {label:46s} {r}", flush=True)
try: socket.socket(socket.AF_INET, socket.SOCK_DGRAM).sendto(b"x", ("1.1.1.1", 53)); print("  UDP to 1.1.1.1:53                                  SENT")
except Exception as e: print(f"  UDP to 1.1.1.1:53                                  blocked ({e.strerror})")
