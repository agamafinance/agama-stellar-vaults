# Agama's Fly.io machines: testnet keeper and watchdog, mainnet monitoring (deploy/fly/README.md).
# Runs as root: Fly mounts the state volume as root. No port is exposed.
FROM python:3.12-slim@sha256:5b5fe805d367f8f5a359ded6ab2652b7f9a206453ee6ee789c0045ba6ec15016

# Pinned versions and checksums, computed once from the release files (bump both together)
ARG STELLAR_CLI=28.1.0
ARG STELLAR_SHA=c1680deee94301d33ada7a17f98411e642a4248c727afbd2e43050d345746462
ARG FOUNDRY=v1.11.0
ARG FOUNDRY_SHA=efd0d8fedb6d8d07c33a66ce3743fe146b63d5f7f673f3e5b77538a0e9088b99
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl libdbus-1-3 \
 && rm -rf /var/lib/apt/lists/* && cd /tmp \
 && curl -fsSL -o stellar.tgz "https://github.com/stellar/stellar-cli/releases/download/v${STELLAR_CLI}/stellar-cli-${STELLAR_CLI}-x86_64-unknown-linux-gnu.tar.gz" \
 && echo "${STELLAR_SHA}  stellar.tgz" | sha256sum -c - \
 && tar -xzf stellar.tgz -C /usr/local/bin stellar \
 && curl -fsSL -o foundry.tgz "https://github.com/foundry-rs/foundry/releases/download/${FOUNDRY}/foundry_${FOUNDRY}_linux_amd64.tar.gz" \
 && echo "${FOUNDRY_SHA}  foundry.tgz" | sha256sum -c - \
 && tar -xzf foundry.tgz -C /usr/local/bin cast \
 && rm -f /tmp/*.tgz \
 && stellar --version && cast --version

WORKDIR /app
COPY scripts/keeper.py scripts/bond_price.py scripts/auto.py scripts/epochs.py scripts/settle_ms.py scripts/cctp_relay.py scripts/partner_cycle.py scripts/alert.py scripts/activity.py scripts/stellar_ms.py scripts/mainnet_preflight.py scripts/monitor.py scripts/beat.py scripts/
# testnet-app.json, and mainnet.json: DEP picks one
COPY deployments/*.json deployments/
COPY deploy/fly/run.sh deploy/fly/watch.sh deploy/fly/monitor.sh deploy/fly/price.sh deploy/fly/auto.sh /app/
ENV PYTHONUNBUFFERED=1
CMD ["/app/run.sh"]
