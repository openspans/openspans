# openspans demo

```sh
docker compose up
```

The compose file is self-contained: it runs the published image, with the router's and the
Collector's configs inline, so you can download it on its own and run it anywhere:

```sh
curl -fsSLO https://raw.githubusercontent.com/openspans/openspans/main/deploy/compose/demo/docker-compose.yml
docker compose up
```

A load generator (`telemetrygen`) sends traces to the router for 60 seconds. The router
forwards each one to all three destinations.

- Jaeger: http://localhost:16686 (service `demo-agent`)
- Phoenix: http://localhost:6006
- Router metrics: http://localhost:9464/metrics, health: http://localhost:8888/healthz
- Collector: `docker compose logs collector` (debug exporter)

Send your own traces to `localhost:4318` (OTLP/HTTP) or `localhost:4317` (OTLP/gRPC).
Stop with `docker compose down`.

## Exposure

Every published port (OTLP 4318 and 4317, admin 8888, metrics 9464, Jaeger 16686, Phoenix 6006)
binds to `127.0.0.1`, so only the machine running the demo can reach it. Phoenix and Jaeger run
without auth, and the router's admin API can reload its config.

To reach the demo from another machine on purpose, set the bind address:

```sh
OPENSPANS_DEMO_BIND=0.0.0.0 docker compose up
```

Remote exposure is not safe as shipped. Before you do it, require a key on ingest
(`OPENSPANS_KEY`, see [docs/operations.md](../../../docs/operations.md#openspans_key)), put TLS in
front of the router (a reverse proxy or load balancer), and keep 8888, 16686 and 6006 off the
network.
