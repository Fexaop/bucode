#!/usr/bin/env python3
"""Create a minimal VSIX (ZIP with files under extension/) for tests."""
import os
import sys
import zipfile

out_path = sys.argv[1]
source_dir = sys.argv[2]
with zipfile.ZipFile(out_path, 'w', zipfile.ZIP_DEFLATED) as zf:
    for root, dirs, files in os.walk(source_dir):
        dirs.sort()
        files.sort()
        for name in files:
            full = os.path.join(root, name)
            rel = os.path.relpath(full, source_dir).replace(os.sep, '/')
            zf.write(full, 'extension/' + rel)
