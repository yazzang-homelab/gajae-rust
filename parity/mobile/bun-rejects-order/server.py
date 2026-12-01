# 답(A)과 그 뒤의 이벤트(B)를 한 번에 보내고, 그 뒤 요청마다 답(C, D)을 보내는 최소 웹소켓 서버.
import base64, hashlib, socket, struct, sys, threading

def frame(payload):
    n = len(payload)
    head = bytes([0x82, n]) if n < 126 else bytes([0x82, 126]) + struct.pack(">H", n)
    return head + payload

def serve(c):
    c.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    data = b""
    while b"\r\n\r\n" not in data:
        chunk = c.recv(4096)
        if not chunk: return
        data += chunk
    key = [l.split(b": ")[1] for l in data.split(b"\r\n") if l.lower().startswith(b"sec-websocket-key")][0]
    accept = base64.b64encode(hashlib.sha1(key + b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest())
    c.sendall(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: " + accept + b"\r\n\r\n")
    try:
        if not c.recv(4096): return
        c.sendall(frame(b"A" * 564) + frame(b"B" * 151))  # 한 번의 쓰기: 한 번의 읽기로 같이 간다
        for letter in (b"C", b"D"):
            if not c.recv(4096): return
            c.sendall(frame(letter * 80))
        c.recv(4096)
    except OSError:
        pass
    finally:
        c.close()

s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("127.0.0.1", int(sys.argv[1]))); s.listen(64)
while True:
    c, _ = s.accept()
    threading.Thread(target=serve, args=(c,), daemon=True).start()
