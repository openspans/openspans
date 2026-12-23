#!/usr/bin/env python3
"""The npm package and the PyPI wheels, from a release's tarballs (docs/release.md).

    scripts/packages.py <version> <out> <tarball>...

Writes <out>/npm (one package holding every binary given) and <out>/wheels (one wheel each).
"""
import base64, hashlib, json, pathlib, shutil, sys, tarfile, zipfile

ABOUT = "Router for AI agent traces: redact once, send each tool what it may see"
REPO = "https://github.com/openspans/openspans"
# (not the repository's README: its relative links and pictures break on both sites)
README = f"""# OpenSpans

An open-source router for AI agent traces. Your agents send their traces once, over OpenTelemetry;
OpenSpans redacts them per destination and sends each tool (Langfuse, Datadog, Braintrust, S3 and
others) only what it may see.

    openspans run --config config.yaml

This package is the release's own binary for Linux and macOS, on x86_64 and arm64. The macOS one has
every destination but NATS.

[Docs](https://openspans.github.io/openspans/docs/) · [Source and changelog]({REPO})
"""
# each release target: node's `platform-arch`, and the wheel's platform tags (the Linux binaries are
# static, so any libc will do; the Macs' are the oldest macOS release.yml builds for)
TARGETS = {
    "x86_64-unknown-linux-musl": ("linux-x64", "manylinux_2_17_x86_64.musllinux_1_1_x86_64"),
    "aarch64-unknown-linux-musl": ("linux-arm64", "manylinux_2_17_aarch64.musllinux_1_1_aarch64"),
    "x86_64-apple-darwin": ("darwin-x64", "macosx_11_0_x86_64"),
    "aarch64-apple-darwin": ("darwin-arm64", "macosx_11_0_arm64"),
}


def wheel(out, version, tags, binary, licence):
    info = f"openspans-{version}.dist-info"
    meta = (
        f"Metadata-Version: 2.4\nName: openspans\nVersion: {version}\nSummary: {ABOUT}\n"
        f"License-Expression: Apache-2.0\nLicense-File: LICENSE\nProject-URL: Source, {REPO}\n"
        "Description-Content-Type: text/markdown\n\n"
    )
    tag_lines = "".join(f"Tag: py3-none-{t}\n" for t in tags.split("."))
    files = {
        f"openspans-{version}.data/scripts/openspans": binary,
        f"{info}/METADATA": (meta + README).encode(),
        f"{info}/WHEEL": f"Wheel-Version: 1.0\nGenerator: openspans\nRoot-Is-Purelib: false\n{tag_lines}".encode(),
        f"{info}/licenses/LICENSE": licence,
    }
    digest = lambda data: base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b"=").decode()
    record = "".join(f"{name},sha256={digest(data)},{len(data)}\n" for name, data in files.items())
    files[f"{info}/RECORD"] = f"{record}{info}/RECORD,,\n".encode()
    with zipfile.ZipFile(out / f"openspans-{version}-py3-none-{tags}.whl", "w", zipfile.ZIP_DEFLATED) as z:
        for name, data in files.items():
            entry = zipfile.ZipInfo(name)
            entry.compress_type = zipfile.ZIP_DEFLATED
            entry.external_attr = (0o100755 if name.endswith("/openspans") else 0o100644) << 16
            z.writestr(entry, data)


def main(version, out, *tarballs):
    npm, wheels = pathlib.Path(out, "npm"), pathlib.Path(out, "wheels")
    npm.mkdir(parents=True)
    wheels.mkdir()
    for tarball in tarballs:
        name = pathlib.Path(tarball).name.removesuffix(".tar.gz")
        platform, tags = TARGETS[name.removeprefix(f"openspans-v{version}-")]
        with tarfile.open(tarball) as t:
            binary, licence = (t.extractfile(f"{name}/{f}").read() for f in ("openspans", "LICENSE"))
        wheel(wheels, version, tags, binary, licence)
        path = npm / "bin" / platform / "openspans"
        path.parent.mkdir(parents=True)
        path.write_bytes(binary)
        path.chmod(0o755)
        (npm / "LICENSE").write_bytes(licence)
    (npm / "README.md").write_text(README)
    shutil.copy(pathlib.Path(__file__).with_name("npm.js"), npm / "openspans.js")
    package = {
        "name": "openspans", "version": version, "description": ABOUT, "license": "Apache-2.0",
        "repository": {"type": "git", "url": f"git+{REPO}.git"}, "homepage": "https://openspans.com",
        "bin": {"openspans": "openspans.js"}, "files": ["bin", "openspans.js"],
        "os": ["linux", "darwin"], "cpu": ["x64", "arm64"], "engines": {"node": ">=18"},
    }
    (npm / "package.json").write_text(json.dumps(package, indent=2) + "\n")


main(*sys.argv[1:])
