//! The product as an operator meets it: the built binary, started with a config file written the
//! way an operator writes it, real OTLP over HTTP and gRPC, destinations as fake receivers on real
//! ports. A scenario sees only what an operator sees: answers on the wire, what destinations
//! receive, `/metrics`, `/readyz`, `/v1/admin/*`, the exit code. One module per area; helpers in
//! `support`.
mod ack;
mod admin;
mod auth;
mod cli;
mod delivery;
mod doctor;
mod grpc;
mod ingest;
mod json_logs;
mod logs;
mod ops;
mod routing;
mod sinks;
mod startup;
mod support;
