#!/usr/bin/env python3
"""Who is still running: the machines watch each other over Fly's private network (docs/ALERTS.md, "Une machine arrêtée").

    beat.py serve                                        # answers how old this machine's last finished round is
    beat.py done                                         # this machine finished a round
    beat.py check --state S name=host:limit_seconds ...  # reports a machine silent, or stuck, for longer than --grace

A machine that is stopped, unreachable or stuck in a round sends no alert itself: another one does. The age of the last
round is on the volume, so a restart does not hide a machine that restarts without ever finishing one.
"""
import argparse
import http.server
import json
import os
import socket
import sys
import time
import urllib.request

PORT = 8081
BEAT = os.path.join(os.environ.get("DATA", "/data"), "beat")


def age(now=None):
    try:
        return (now or time.time()) - os.path.getmtime(BEAT)
    except OSError:
        return None


class Handler(http.server.BaseHTTPRequestHandler):
    timeout = 10

    def do_GET(self):
        body = json.dumps({"age": age()}).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *a):
        pass


class Server(http.server.ThreadingHTTPServer):
    address_family = socket.AF_INET6  # Fly's private network is IPv6 only
    daemon_threads = True


def ask(host):
    with urllib.request.urlopen(f"http://{host}:{PORT}/", timeout=10) as r:
        return json.load(r)["age"]


def check(peers, state, grace, now, ask=ask):
    """[(name, why)] of the machines not seen well for `grace` seconds; `state` keeps when each last was."""
    out = []
    for name, host, limit in peers:
        try:
            a = ask(host)
            why = None if a is not None and a <= limit else "answers, but has finished no round yet" if a is None \
                else f"answers, but its last finished round is {a / 60:.0f} min old"
        except Exception as e:
            why = f"does not answer ({type(e).__name__})"
        if why is None:
            state[name] = now
        elif now - state.setdefault(name, now) >= grace:
            out.append((name, f"{why}; last seen well {(now - state[name]) / 60:.0f} min ago"))
    return out


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("cmd", choices=["serve", "done", "check"])
    ap.add_argument("peers", nargs="*", help="name=host:limit_seconds")
    ap.add_argument("--state")
    ap.add_argument("--grace", type=int, default=600)
    ap.add_argument("--quiet", action="store_true", help="no line when all is well")
    a = ap.parse_intermixed_args()  # options may come between the command and the machines
    if a.cmd == "serve":
        Server(("::", PORT), Handler).serve_forever()
    if a.cmd == "done":
        with open(BEAT, "w") as f:
            f.write(str(int(time.time())))
        return 0
    peers = []
    for p in a.peers:
        name, rest = p.split("=", 1)
        host, limit = rest.rsplit(":", 1)
        peers.append((name, host, int(limit)))
    try:
        with open(a.state) as f:
            state = json.load(f)
    except (OSError, ValueError):
        state = {}
    down = check(peers, state, a.grace, time.time())
    for name, why in down:
        print(f"{time.strftime('%FT%T', time.gmtime())} ALERT [machine.down] {name}: {why}", flush=True)
    if not down and not a.quiet:
        print(f"{time.strftime('%FT%T', time.gmtime())} INFO  machines: {', '.join(p[0] for p in peers)} watched", flush=True)
    with open(a.state + ".tmp", "w") as f:
        json.dump(state, f)
    os.replace(a.state + ".tmp", a.state)
    return 0


if __name__ == "__main__":
    sys.exit(main())
