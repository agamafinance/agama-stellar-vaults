# Agama testnet keeper on Fly.io: the same rounds as .github/workflows/keeper.yml, in a loop.
# Runs as root: Fly mounts the state volume as root. No port is exposed.
FROM python:3.12-slim

ARG STELLAR_CLI=28.1.0
ARG FOUNDRY=v1.11.0
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl libdbus-1-3 \
 && rm -rf /var/lib/apt/lists/* \
 && curl -fsSL "https://github.com/stellar/stellar-cli/releases/download/v${STELLAR_CLI}/stellar-cli-${STELLAR_CLI}-x86_64-unknown-linux-gnu.tar.gz" \
    | tar -xz -C /usr/local/bin stellar \
 && cd /tmp && curl -fsSLO "https://github.com/foundry-rs/foundry/releases/download/${FOUNDRY}/foundry_${FOUNDRY}_linux_amd64.tar.gz" \
 && curl -fsSLO "https://github.com/foundry-rs/foundry/releases/download/${FOUNDRY}/foundry_${FOUNDRY}_linux_amd64.sha256" \
 && grep "foundry_${FOUNDRY}_linux_amd64.tar.gz" "foundry_${FOUNDRY}_linux_amd64.sha256" | sha256sum -c - \
 && tar -xzf "foundry_${FOUNDRY}_linux_amd64.tar.gz" -C /usr/local/bin cast \
 && rm -f /tmp/foundry_* \
 && stellar --version && cast --version

WORKDIR /app
COPY scripts/keeper.py scripts/cctp_relay.py scripts/partner_cycle.py scripts/alert.py scripts/
COPY deployments/testnet-app.json deployments/
COPY deploy/fly/run.sh /app/run.sh
ENV PYTHONUNBUFFERED=1
CMD ["/app/run.sh"]
