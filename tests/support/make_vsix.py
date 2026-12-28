#!/usr/bin/env python3
"""Create a minimal, VSIX-shaped ZIP for tests.

The payload lives under ``extension/`` (what ``vsix::install_vsix`` reads),
with the standard root ``extension.vsixmanifest`` and
``[Content_Types].xml`` files generated from the source ``package.json`` so
archives also exercise the layout of real marketplace VSIX packages.
"""
import json
import os
import sys
import xml.sax.saxutils as saxutils
import zipfile

CONTENT_TYPES = {
    ".vsixmanifest": "text/xml",
    ".json": "application/json",
    ".js": "application/javascript",
    ".mjs": "application/javascript",
    ".cjs": "application/javascript",
    ".ts": "text/plain",
    ".md": "text/markdown",
    ".txt": "text/plain",
    ".html": "text/html",
    ".css": "text/css",
    ".svg": "image/svg+xml",
    ".png": "image/png",
    ".jpg": "image/jpeg",
    ".jpeg": "image/jpeg",
    ".gif": "image/gif",
    ".webp": "image/webp",
    ".xml": "text/xml",
    ".vsix": "application/octet-stream",
    ".wasm": "application/wasm",
    ".py": "text/x-python",
}

out_path = sys.argv[1]
source_dir = sys.argv[2]

manifest = {}
manifest_path = os.path.join(source_dir, "package.json")
try:
    with open(manifest_path, "r", encoding="utf-8") as fh:
        loaded = json.load(fh)
        if isinstance(loaded, dict):
            manifest = loaded
except (OSError, ValueError):
    manifest = {}

name = str(manifest.get("name") or os.path.basename(os.path.abspath(source_dir)) or "extension")
publisher = str(manifest.get("publisher") or "")
version = str(manifest.get("version") or "0.0.0")
display_name = str(manifest.get("displayName") or name)
description = str(manifest.get("description") or "")

q = saxutils.quoteattr
vsix_manifest = (
    '<?xml version="1.0" encoding="utf-8"?>\n'
    '<PackageManifest Version="2.0.0" '
    'xmlns="http://schemas.microsoft.com/developer/vsx-schema/2011" '
    'xmlns:d="http://schemas.microsoft.com/developer/vsx-schema-design/2011">\n'
    "  <Metadata>\n"
    f"    <Identity Language=\"en-US\" Id={q(name)} Version={q(version)} Publisher={q(publisher)} />\n"
    f"    <DisplayName>{saxutils.escape(display_name)}</DisplayName>\n"
    f"    <Description xml:space=\"preserve\">{saxutils.escape(description)}</Description>\n"
    "    <Tags>test</Tags>\n"
    "    <Categories>Other</Categories>\n"
    "    <Properties>\n"
    "      <Property Id=\"Microsoft.VisualStudio.Code.Engine\" Value=\"^1.80.0\" />\n"
    "    </Properties>\n"
    "  </Metadata>\n"
    "  <Installation>\n"
    '    <InstallationTarget Id="Microsoft.VisualStudio.Code" />\n'
    "  </Installation>\n"
    "  <Dependencies />\n"
    "  <Assets>\n"
    '    <Asset Type="Microsoft.VisualStudio.Code.Manifest" '
    'Path="extension/package.json" Addressable="true" />\n'
    "  </Assets>\n"
    "</PackageManifest>\n"
)

files = []
extensions = {".vsixmanifest", ".json"}
for root, dirs, names in os.walk(source_dir):
    dirs.sort()
    names.sort()
    for entry in names:
        full = os.path.join(root, entry)
        rel = os.path.relpath(full, source_dir).replace(os.sep, "/")
        files.append((full, "extension/" + rel))
        ext = os.path.splitext(entry)[1].lower()
        if ext:
            extensions.add(ext)

content_types = (
    '<?xml version="1.0" encoding="utf-8"?>\n'
    '<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">\n'
    + "".join(
        f'  <Default Extension={q(ext)} ContentType={q(CONTENT_TYPES.get(ext, "application/octet-stream"))} />\n'
        for ext in sorted(extensions)
    )
    + "</Types>\n"
)

with zipfile.ZipFile(out_path, "w", zipfile.ZIP_DEFLATED) as zf:
    zf.writestr("extension.vsixmanifest", vsix_manifest.encode("utf-8"))
    zf.writestr("[Content_Types].xml", content_types.encode("utf-8"))
    for full, arcname in files:
        zf.write(full, arcname)
