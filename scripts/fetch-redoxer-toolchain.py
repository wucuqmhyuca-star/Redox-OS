#!/usr/bin/env python3
"""Fetch the prebuilt Redox toolchain sysroot from Docker Hub.

static.redox-os.org (where mk/prefix.mk normally downloads gcc/rust/clang
install tarballs) is behind a Cloudflare IP-reputation block that rejects
datacenter IPs, including GitHub Actions runners. The official
docker.io/redoxos/redoxer image contains the same sysroot: its build runs
`redoxer toolchain`, which downloads relibc-install.tar.gz (the merged
gcc+rust+clang sysroot, see mk/prefix.mk) into
/root/.redoxer/x86_64-unknown-redox/toolchain. That step is one image layer
(~490 MB compressed) served from Docker Hub's CloudFront CDN, which is
reachable from runners.

This script resolves that layer through the registry API (no docker daemon
needed), verifies its sha256 against the layer digest, and extracts the
toolchain tree to --dest. The image digest is pinned for reproducibility;
if the pinned manifest disappears, it falls back to the `latest` tag and
re-discovers the layer by searching the image history for the
`redoxer toolchain` step.
"""

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
import urllib.request

REPO = "redoxos/redoxer"
PINNED_MANIFEST = (
    "sha256:cc4a8322efcb5272230b1f84f70f72690f675ad5d56cebf235aef7b98c387f68"
)
TOOLCHAIN_PATH = "root/.redoxer/x86_64-unknown-redox/toolchain"
REQUIRED_BINARIES = [
    "bin/cargo",
    "bin/rustc",
    "bin/clang-21",
    "bin/x86_64-unknown-redox-gcc",
    "bin/libtoolize.orig",
]


def get_json(url, token=None, accept=None):
    req = urllib.request.Request(url)
    if token:
        req.add_header("Authorization", f"Bearer {token}")
    if accept:
        req.add_header("Accept", accept)
    with urllib.request.urlopen(req) as resp:
        return json.load(resp)


def fetch_token():
    data = get_json(
        "https://auth.docker.io/token"
        f"?service=registry.docker.io&scope=repository:{REPO}:pull"
    )
    return data["token"]


def find_toolchain_layer(token, reference):
    accept = (
        "application/vnd.oci.image.manifest.v1+json, "
        "application/vnd.docker.distribution.manifest.v2+json"
    )
    manifest = get_json(
        f"https://registry-1.docker.io/v2/{REPO}/manifests/{reference}",
        token=token,
        accept=accept,
    )
    # Multi-arch index: pick linux/amd64.
    if "manifests" in manifest:
        for entry in manifest["manifests"]:
            platform = entry.get("platform", {})
            if platform.get("os") == "linux" and platform.get("architecture") == "amd64":
                return find_toolchain_layer(token, entry["digest"])
        raise RuntimeError("no linux/amd64 manifest in index")
    config = get_json(
        f"https://registry-1.docker.io/v2/{REPO}/blobs/"
        f"{manifest['config']['digest']}",
        token=token,
    )
    layers = manifest["layers"]
    # history[] includes empty-layer entries; non-empty ones map 1:1 to layers.
    layer_index = -1
    for entry in config.get("history", []):
        if entry.get("empty_layer"):
            continue
        layer_index += 1
        if "redoxer toolchain" in entry.get("created_by", ""):
            return layers[layer_index]
    raise RuntimeError("no 'redoxer toolchain' layer in image history")


def download_layer(token, layer, path):
    digest = layer["digest"]
    req = urllib.request.Request(
        f"https://registry-1.docker.io/v2/{REPO}/blobs/{digest}"
    )
    req.add_header("Authorization", f"Bearer {token}")
    sha = hashlib.sha256()
    total = 0
    with urllib.request.urlopen(req) as resp, open(path, "wb") as out:
        while True:
            chunk = resp.read(1024 * 1024)
            if not chunk:
                break
            sha.update(chunk)
            out.write(chunk)
            total += len(chunk)
    expected = digest.split(":", 1)[1]
    if sha.hexdigest() != expected:
        raise RuntimeError(
            f"layer sha256 mismatch: got {sha.hexdigest()}, want {expected}"
        )
    print(f"downloaded {total} bytes, sha256 verified ({digest})")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--dest", required=True)
    args = parser.parse_args()
    dest = os.path.abspath(args.dest)
    partial = dest + ".partial"
    tarball = dest + ".layer.tar.gz"

    token = fetch_token()
    try:
        layer = find_toolchain_layer(token, PINNED_MANIFEST)
    except Exception as err:  # pinned digest GC'd: resolve latest instead
        print(f"pinned manifest failed ({err}); falling back to latest")
        layer = find_toolchain_layer(token, "latest")
    print(f"toolchain layer: {layer['digest']} ({layer.get('size')} bytes)")

    os.makedirs(os.path.dirname(dest), exist_ok=True)
    download_layer(token, layer, tarball)
    try:
        shutil.rmtree(partial, ignore_errors=True)
        os.makedirs(partial)
        # Strip root/.redoxer/x86_64-unknown-redox/toolchain (4 components).
        subprocess.run(
            [
                "tar", "--extract", "--gzip", "--file", tarball,
                "--directory", partial, "--no-same-owner",
                "--strip-components=4", TOOLCHAIN_PATH,
            ],
            check=True,
        )
    finally:
        os.unlink(tarball)

    for rel in REQUIRED_BINARIES:
        path = os.path.join(partial, rel)
        if not os.path.isfile(path):
            raise RuntimeError(f"extracted toolchain missing {rel}")
    shutil.rmtree(dest, ignore_errors=True)
    os.rename(partial, dest)
    print(f"toolchain extracted to {dest}")


if __name__ == "__main__":
    sys.exit(main())
