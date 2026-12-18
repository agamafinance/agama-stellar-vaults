#!/usr/bin/env python3
"""Telegram alerts for the keeper loop.

    some-command | alert.py tee        # echoes every line, sends the ALERT lines
    alert.py send "text"               # sends one message (start-up, heartbeat)
    alert.py heartbeat "text"          # sends at most once per ALERT_HEARTBEAT_SECS

Env: ALERT_TELEGRAM_TOKEN, ALERT_TELEGRAM_CHAT (both needed, or nothing is sent),
ALERT_PREFIX (default "Agama testnet"), ALERT_STATE (default /data/alert-state.json),
ALERT_REPEAT_SECS (default 21600: the same alert is sent again at most every 6 h; when only
its numbers changed, after 1 h; a freeze, guardian or halt alert after 15 min),
ALERT_HEARTBEAT_SECS (default 86400).

Only ALERT lines are sent: WARN lines (stale NAV relayed, one RPC down out of six) are
routine and stay in the logs. A transient RPC error (rate limit, queue full, timeout)
is sent only when it comes back in the next round, so one hiccup does not page anyone.
The token never appears in the output, even when Telegram refuses the request.
"""
import json
import os
import re
import sys
import time
import urllib.request

TRANSIENT = re.compile(r"retry later|queue full|timed? ?out|rate limit|(?<![\d.,])(?:429|50[234])(?![\d.,])|"
                       r"temporarily|connection reset|block not found", re.I)
URGENT = re.compile(r"freeze|guardian|halt", re.I)  # never held, never muted for long
PENDING_SECS = 3600  # a transient alert seen again within this window is real


def env(k, default=""):
    return os.environ.get(k, default)


def state_path():
    return env("ALERT_STATE", "/data/alert-state.json")


def load():
    try:
        with open(state_path()) as f:
            return json.load(f)
    except (OSError, ValueError):
        return {}


def save(s):
    try:
        tmp = state_path() + ".tmp"
        with open(tmp, "w") as f:
            json.dump(s, f)
        os.replace(tmp, state_path())
    except OSError as e:  # a full disk must not break the pipe of the step being logged
        print(f"WARN  alert state not saved: {type(e).__name__}", flush=True)


def post(text):
    token, chat = env("ALERT_TELEGRAM_TOKEN"), env("ALERT_TELEGRAM_CHAT")
    if not token or not chat:
        return False
    body = json.dumps({"chat_id": chat, "text": text[:4000],
                       "disable_web_page_preview": True}).encode()
    req = urllib.request.Request(f"https://api.telegram.org/bot{token}/sendMessage", body,
                                 {"Content-Type": "application/json"})
    try:
        urllib.request.urlopen(req, timeout=10).read()
        return True
    except Exception as e:  # the sink failing must never stop the keeper
        code = getattr(e, "code", "")
        print(f"WARN  telegram send failed: {type(e).__name__} {code}".rstrip(), flush=True)
        return False


def fmt(icon, msg):
    return f"{icon} {env('ALERT_PREFIX', 'Agama testnet')}\n{msg}"


def key(msg):
    """Same alert with different numbers or timestamps = same key."""
    return re.sub(r"\d+([.,]\d+)*", "#", msg)[:200]


def alert(msg, now=None, s=None):
    """Decides and sends; returns what happened (for tests and logs)."""
    now = now or time.time()
    own = s is None
    s = load() if own else s
    sent, pending, last = s.setdefault("sent", {}), s.setdefault("pending", {}), s.setdefault("text", {})
    k = key(msg)
    urgent = bool(URGENT.search(msg))
    quiet = 900 if urgent else int(env("ALERT_REPEAT_SECS", "21600")) if last.get(k) == msg else 3600
    if k in sent and now - sent[k] < quiet:
        result = "repeat"
    elif not urgent and TRANSIENT.search(msg) and (k not in pending or now - pending[k] > PENDING_SECS):
        pending[k] = now
        result = "pending"
    elif post(fmt("🚨", msg)):
        pending.pop(k, None)
        sent[k], last[k] = now, msg
        result = "sent"
    else:
        result = "unsent"  # not marked sent: the next occurrence tries again
    for old in [x for x in last if x not in sent]:
        del last[old]
    for d in (sent, pending):  # forget what is older than a day
        for old in [x for x, t in d.items() if now - t > 86400]:
            del d[old]
    if own:
        save(s)
    return result


ALERT_LINE = re.compile(r"(?:^|\s)ALERT\s+(.*)")


EXITED = re.compile(r"exited \d+$")


def tee():
    """Never raises while reading: the step piping into it must not get a broken pipe."""
    held = False  # a transient error is on hold: its "step exited 1" follow-up is held too
    for line in sys.stdin:
        sys.stdout.write(line)
        sys.stdout.flush()
        m = ALERT_LINE.search(line)
        if m:
            msg = m.group(1).strip()
            if held and EXITED.search(msg):
                held = False  # holds only the "step exited" line that follows the transient error
                continue
            try:
                held = alert(msg) == "pending"
            except Exception as e:
                held = False
                print(f"WARN  alert not processed: {type(e).__name__}", flush=True)


def main():
    cmd = sys.argv[1] if len(sys.argv) > 1 else ""
    if cmd == "tee":
        tee()
    elif cmd == "send" and len(sys.argv) > 2:
        post(fmt("ℹ️", sys.argv[2]))
    elif cmd == "heartbeat" and len(sys.argv) > 2:
        s, now = load(), time.time()
        if now - s.get("heartbeat", 0) >= int(env("ALERT_HEARTBEAT_SECS", "86400")):
            if post(fmt("✅", sys.argv[2])):
                s["heartbeat"] = now
                save(s)
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main()
