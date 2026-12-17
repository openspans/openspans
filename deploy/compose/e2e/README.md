# e2e

`./run.sh` builds the image, starts router + Jaeger + Phoenix + Collector, sends spans with
telemetrygen, and asserts they arrived (matching trace IDs in the Jaeger and Phoenix APIs, Collector logs, router `/metrics`).
Needs Docker Compose, curl and Python 3. Ports used: 14317, 14318, 18888, 19464, 16686, 16006.
