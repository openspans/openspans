#!/usr/bin/env python3
"""Assert properties of the rendered chart that `helm lint` and kubeconform cannot see.

- NetworkPolicy: `metricsFrom` peers reach 9464 only, `adminFrom` peers reach 8888 only, the
  release's own namespace reaches both, ingest stays open on 4317/4318, and the default opens
  nothing extra.
- Image: the tag by default, `repository@digest` when `image.digest` is set (the tag is ignored).

Needs helm and PyYAML. Run from anywhere: deploy/helm/check_rendered.py
"""
import pathlib
import subprocess
import sys

import yaml

ROOT = pathlib.Path(__file__).resolve().parents[2]
CHART = ROOT / "deploy/helm/openspans"
NS_KEY = "kubernetes.io/metadata.name"
failed = False


def render(*args):
    out = subprocess.run(
        ["helm", "template", "t", str(CHART), *args], check=True, capture_output=True, text=True
    ).stdout
    return [d for d in yaml.safe_load_all(out) if d]


def kind(docs, k):
    return next(d for d in docs if d["kind"] == k)


def ports(docs, match):
    """Sorted ports of the ingress rules with a `from` peer satisfying `match`."""
    rules = kind(docs, "NetworkPolicy")["spec"]["ingress"]
    return sorted({p["port"] for r in rules if any(match(f) for f in r.get("from", [])) for p in r["ports"]})


def check(name, want, got):
    global failed
    if want == got:
        print(f"ok   {name}")
    else:
        print(f"FAIL {name}: expected {want!r}, got {got!r}", file=sys.stderr)
        failed = True


def ns(name):
    return lambda peer: peer.get("namespaceSelector", {}).get("matchLabels", {}).get(NS_KEY) == name


np = render("-f", str(CHART / "ci/policy-values.yaml"))
check("metricsFrom peer reaches 9464 only", [9464], ports(np, ns("monitoring")))
check("adminFrom peer reaches 8888 only", [8888], ports(np, ns("ops")))
check("own namespace reaches 8888 and 9464", [8888, 9464], ports(np, lambda p: p.get("podSelector") == {}))
open_rules = [r for r in kind(np, "NetworkPolicy")["spec"]["ingress"] if "from" not in r]
check("ingest is open on 4317 and 4318 only", [4317, 4318], sorted(p["port"] for r in open_rules for p in r["ports"]))

dflt = render("--set", "networkPolicy.enabled=true", "--set", "networkPolicy.metricsFrom[0].ipBlock.cidr=10.0.0.0/8")
cidr = lambda p: p.get("ipBlock", {}).get("cidr") == "10.0.0.0/8"
check("metricsFrom alone does not reach 8888", [9464], ports(dflt, cidr))
check("default adminFrom opens no extra peer", [8888, 9464], ports(dflt, lambda p: p.get("podSelector") == {}))
check("default has no admin peer rule", 2, len(kind(dflt, "NetworkPolicy")["spec"]["ingress"]) - 1)


def image(*args):
    return kind(render(*args), "Deployment")["spec"]["template"]["spec"]["containers"][0]["image"]


repo = "get.openspans.com/openspans/openspans"
version = yaml.safe_load((CHART / "Chart.yaml").read_text())["appVersion"]
digest = "sha256:" + "0123456789abcdef" * 4
check("image defaults to the app version tag", f"{repo}:{version}", image())
check("image.digest renders repository@digest", f"{repo}@{digest}", image("--set", f"image.digest={digest}"))
check(
    "image.tag is ignored when a digest is set",
    f"{repo}@{digest}",
    image("--set", f"image.digest={digest}", "--set", "image.tag=9.9.9"),
)
sys.exit(1 if failed else 0)
