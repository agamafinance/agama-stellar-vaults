#!/usr/bin/env python3
"""Ethereum leg of the keeper: completes the CCTP transfers the private-credit adapter
dispatches, so the USDC lands on Agama's Ethereum account without a manual step.

    RELAYER_KEY=0x... python3 scripts/cctp_relay.py --deployment deployments/testnet-app.json \
        [--state relay-state.json] [--dry-run] [--lookback 50]

Each run:

1. Lists the operator's recent Stellar transactions (Horizon) and asks Circle
   Iris for the CCTP message each one burned.
2. For every message that is attested (`complete`), goes to the deployment's
   recipient and whose nonce is not used yet on the Ethereum
   MessageTransmitterV2, sends `receiveMessage(message, attestation)`.
   Messages to another recipient are refused (alert), never relayed.
3. Reports whether Agama's account holds partner KYC; without it no order can be
   posted, so the subscription leg (BID order, then `confirm_subscription`)
   waits and is reported as such.

The relayer needs no role: the burns name no destination caller, so any funded
account can complete them, and the USDC always goes to the burn's recipient.
Keep it a dedicated key with a little ETH, never the Agama account's key.
"""
import argparse, json, os, subprocess, sys, time, urllib.error, urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from alert import redact  # noqa: E402  (RPC URLs carry provider keys)
from partner_cycle import one_per_host  # noqa: E402

IRIS = {"testnet": "https://iris-api-sandbox.circle.com", "mainnet": "https://iris-api.circle.com"}
TRANSMITTER = {"testnet": "0xE737e5cEBEEBa77EFE34D4aa090756590b1CE275",
               "mainnet": "0x81D40F21F12A8F0E3252Bccb954D722d4c464B64"}
HORIZON = {"testnet": "https://horizon-testnet.stellar.org", "mainnet": "https://horizon.stellar.org"}
USDC_ETH = {"testnet": "0x1c7D4B196Cb0C7B01d743Fbc6116a902379C7238",
            "mainnet": "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"}
STELLAR_DOMAIN = 27


def log(level, msg):
    print(f"{time.strftime('%Y-%m-%dT%H:%M:%S')} {level:5} {msg}", flush=True)


def get(url):
    for attempt in range(4):
        try:
            req = urllib.request.Request(url, headers={"User-Agent": "agama-keeper"})
            with urllib.request.urlopen(req, timeout=20) as r:
                return json.load(r)
        except urllib.error.HTTPError as e:
            if e.code == 404:
                return {}
            err = e
        except Exception as e:
            err = e
        time.sleep(3 * (attempt + 1))
    raise RuntimeError(redact(f"{url}: {err}"))


def cast(*args):
    try:
        p = subprocess.run(["cast", *args], capture_output=True, text=True, timeout=300)
    except subprocess.TimeoutExpired:
        raise RuntimeError(f"cast {args[0]} timed out after 300 s")
    if p.returncode:
        raise RuntimeError(redact(p.stderr.strip())[-300:])
    return p.stdout.strip()


def write_state(path, st):
    """Atomic: a crash mid-write leaves the previous state, never a truncated file."""
    tmp = path + ".tmp"
    with open(tmp, "w") as f:
        json.dump(st, f, indent=1)
        f.flush()
        os.fsync(f.fileno())
    os.replace(tmp, path)


def main():
    try:
        return relay()
    except Exception as e:  # noqa: BLE001 - Horizon, Iris or an RPC failing: one coded alert, not a traceback
        log("ALERT", f"[cctp.failed] cctp: relay stopped: {redact(f'{type(e).__name__}: {e}')[:300]}")
        return 1


def relay():
    ap = argparse.ArgumentParser()
    ap.add_argument("--deployment", required=True)
    ap.add_argument("--state")
    ap.add_argument("--dry-run", action="store_true")
    ap.add_argument("--lookback", type=int, default=50, help="operator transactions to scan")
    a = ap.parse_args()
    d = json.load(open(a.deployment))
    # PARTNER_RPCS (comma-separated, a secret on mainnet: paid providers carry keys in their URLs)
    if os.environ.get("PARTNER_RPCS"):
        d["partner"]["rpcs"] = [u.strip() for u in os.environ["PARTNER_RPCS"].split(",") if u.strip()]
    d["partner"]["rpcs"] = one_per_host(d["partner"]["rpcs"])
    net = d["network"]
    rpc = d["partner"]["rpcs"][0]
    recipient = d["partnerBridge"]["recipient"].lower()
    operator = d["operator"]
    st = {"done": []}
    if a.state and os.path.exists(a.state):
        st.update(json.load(open(a.state)))
    key = os.environ.get("RELAYER_KEY")
    if not key and not a.dry_run:
        log("ALERT", "[config.secret] RELAYER_KEY not set; nothing relayed")
        return 1

    txs = get(f"{HORIZON[net]}/accounts/{operator}/transactions?order=desc&limit={a.lookback}")
    hashes = [r["hash"] for r in txs.get("_embedded", {}).get("records", []) if r["successful"]]
    relayed = pending = failed = 0
    nonce = None
    if key:
        me = cast("wallet", "address", "--private-key", key)
        nonce = int(cast("nonce", me, "--block", "pending", "--rpc-url", rpc))
    for h in hashes:
        if h in st["done"]:
            continue
        msgs = get(f"{IRIS[net]}/v2/messages/{STELLAR_DOMAIN}?transactionHash={h}").get("messages", [])
        if not msgs:
            continue
        for m in msgs:
            dm = m.get("decodedMessage") or {}
            body = dm.get("decodedMessageBody") or {}
            amount = int(body.get("amount", 0)) / 1e6
            if m.get("status") != "complete" or not m.get("attestation", "").startswith("0x"):
                pending += 1
                log("INFO", f"cctp: {h[:10]} {amount:.2f} USDC waiting for Circle's attestation")
                break
            # already received first: a burn made before the recipient changed (e.g. moved to the treasury
            # Safe) is not an alert once it has landed
            used = int(cast("call", TRANSMITTER[net], "usedNonces(bytes32)(uint256)", m["eventNonce"], "--rpc-url", rpc).split()[0])
            if used:
                log("INFO", f"cctp: {h[:10]} {amount:.2f} USDC already received on Ethereum")
                st["done"].append(h)
                break
            if (body.get("mintRecipient") or "").lower()[-40:] != recipient[-40:]:
                log("ALERT", f"[cctp.recipient] cctp: {h[:10]} mints to {body.get('mintRecipient')}, not Agama's account; not relayed")
                st["done"].append(h)
                break
            if a.dry_run:
                log("INFO", f"cctp: DRY-RUN would receive {amount:.2f} USDC ({h[:10]})")
                break
            # one RPC and an explicit nonce: a load-balanced node can lag a
            # transaction behind and hand back a stale nonce
            try:
                out = cast("send", TRANSMITTER[net], "receiveMessage(bytes,bytes)", m["message"], m["attestation"],
                           "--rpc-url", rpc, "--private-key", key, "--nonce", str(nonce), "--json")
                tx = json.loads(out)
                if tx.get("status") not in ("0x1", 1, "1"):
                    raise RuntimeError(f"receiveMessage reverted: {tx.get('transactionHash')}")
            except RuntimeError as e:
                failed += 1
                log("ALERT", f"[cctp.failed] cctp: {h[:10]} {amount:.2f} USDC not received: {str(e)[-200:]}")
                nonce = int(cast("nonce", me, "--block", "pending", "--rpc-url", rpc))
                break
            nonce += 1
            log("INFO", f"cctp: received {amount:.2f} USDC on Ethereum, tx {tx['transactionHash']}")
            relayed += 1
            st["done"].append(h)
            if a.state:
                write_state(a.state, st)
    st["done"] = st["done"][-500:]

    bal = int(cast("call", USDC_ETH[net], "balanceOf(address)(uint256)", recipient, "--rpc-url", rpc).split()[0])
    log("ALERT" if failed else "INFO", ("[cctp.failed] " if failed else "") + f"cctp: {relayed} relayed, {failed} failed, {pending} awaiting attestation; Agama account holds {bal / 1e6:,.2f} USDC")
    if d["partner"].get("kyc"):
        kyc = int(cast("call", d["partner"]["kyc"], "balanceOf(address)(uint256)", recipient, "--rpc-url", rpc).split()[0])
        if kyc:
            log("INFO", "partner: Agama's account holds partner KYC; orders can be posted")
        else:
            log("WARN", "partner: Agama's account has no partner KYC on this deployment: the BID order and "
                        "confirm_subscription wait for the partner to whitelist it")
    if a.state and not a.dry_run:
        write_state(a.state, st)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
