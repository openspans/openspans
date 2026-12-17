# Contributing

Everything about how we work is in [AGENTS.md](AGENTS.md); it applies to people and coding agents
alike. In short:

1. **Test first.** Write the test, watch it fail for the reason you expect, then change the code.
   Say in the pull request which test failed first.
2. **Three layers.** Every feature gets unit and property tests beside the code, integration tests
   in `crates/*/tests`, and an acceptance scenario that runs the real binary
   (`crates/openspans/tests/acceptance`).
3. **Keep the promises** listed in AGENTS.md (no disk, isolated destinations, every drop counted,
   bounded memory, total redaction).

```bash
cargo fmt --all
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
cargo build -p openspans && cargo test -p openspans --test acceptance
examples/check-all.sh && deploy/check-configs.sh   # shipped configs still pass `check`
deploy/compose/e2e/run.sh                          # Docker: real backends
```

CI runs on GitHub's free `ubuntu-latest` runners only. The plan of record is
[docs/PLAN.md](docs/PLAN.md); releases follow [docs/release.md](docs/release.md). Report security
issues privately ([SECURITY.md](SECURITY.md)).
