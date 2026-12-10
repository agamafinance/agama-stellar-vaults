#!/usr/bin/env bash
# STRIDE.md -> Agama-STRIDE-Threat-Model.pdf (pandoc to HTML, headless Chrome to PDF).
# Re-render the diagram first if dataflow.dot changed:
#   dot -Tpng -Gdpi=160 dataflow.dot -o dataflow.png && dot -Tsvg dataflow.dot -o dataflow.svg
set -euo pipefail
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CHROME="/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT

cat > "$TMP/style.css" <<'CSS'
@page { size: letter; margin: 14mm 13mm; }
body { font: 9.4pt/1.45 -apple-system, "Helvetica Neue", Helvetica, Arial, sans-serif; color: #1f2328; }
header.logo { display: flex; align-items: center; gap: 10px; margin-bottom: 4px; }
header.logo img { width: 42px; height: 42px; }
header.logo span { font-size: 10pt; color: #59636e; letter-spacing: .02em; }
h1 { font-size: 19pt; margin: 4px 0 10px; padding-bottom: 6px; border-bottom: 1px solid #d1d9e0; }
h2 { font-size: 14pt; margin: 20px 0 8px; padding-bottom: 4px; border-bottom: 1px solid #d1d9e0; break-after: avoid; }
h3 { font-size: 11.5pt; margin: 16px 0 6px; break-after: avoid; }
code { font: 8.4pt "SF Mono", Menlo, monospace; background: #eff1f3; padding: 1px 3px; border-radius: 3px; }
table { border-collapse: collapse; width: 100%; margin: 8px 0; font-size: 8.6pt; }
th, td { border: 1px solid #d1d9e0; padding: 5px 7px; vertical-align: top; text-align: left; }
th { background: #f6f8fa; }
tr { break-inside: avoid; }
td:first-child { width: 17%; }
img { max-width: 100%; }
p img { display: block; margin: 6px auto; }
ol li, ul li { margin: 3px 0; }
CSS

cat > "$TMP/before.html" <<HTML
<header class="logo"><img src="file://$DIR/agama-logo.png" alt="Agama"><span>Agama Finance · Pre-audit artefact</span></header>
HTML

pandoc "$DIR/STRIDE.md" -f gfm -t html5 --standalone \
  --metadata title="Agama — STRIDE Threat Model" --metadata pagetitle="Agama — STRIDE Threat Model" \
  --css "$TMP/style.css" --include-before-body "$TMP/before.html" \
  --variable title= --resource-path "$DIR" -o "$TMP/stride.html"
# Images relative to the markdown.
sed -i '' "s#src=\"dataflow.png\"#src=\"file://$DIR/dataflow.png\"#" "$TMP/stride.html"

"$CHROME" --headless --disable-gpu --no-first-run --user-data-dir="$TMP/profile" \
  --no-pdf-header-footer --run-all-compositor-stages-before-draw --virtual-time-budget=10000 \
  --print-to-pdf="$DIR/Agama-STRIDE-Threat-Model.pdf" "file://$TMP/stride.html" >/dev/null 2>&1
pdfinfo "$DIR/Agama-STRIDE-Threat-Model.pdf" | grep -E '^(Title|Pages)'
