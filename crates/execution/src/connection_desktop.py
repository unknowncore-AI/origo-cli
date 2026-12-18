import json
import os
import socket
import sys
import threading


def main():
    try:
        connection = socket.create_connection(("127.0.0.1", int(sys.argv[1])), timeout=5)
    except OSError as error:
        print(json.dumps({"error": str(error), "timeout": isinstance(error, TimeoutError)}), flush=True)
        return 1
    connection.settimeout(None)
    print(json.dumps({"ready": True}), flush=True)

    def send():
        try:
            while data := os.read(0, 65536):
                connection.sendall(data)
        except OSError:
            pass
        finally:
            try:
                connection.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass

    threading.Thread(target=send, daemon=True).start()
    try:
        while data := connection.recv(65536):
            sys.stdout.buffer.write(data)
            sys.stdout.buffer.flush()
    except OSError:
        pass
    finally:
        connection.close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
