//! `openspans`: a stateless router for LLM and agent traces.
#![forbid(unsafe_code)]

/// std's `println!`, but a reader that went away (`| head`) is no error: std's panics on it.
/// (Above the modules, so that theirs is this one.)
macro_rules! println {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        if let Err(e) = writeln!(std::io::stdout(), $($arg)*)
            && e.kind() != std::io::ErrorKind::BrokenPipe
        {
            panic!("failed printing to stdout: {e}");
        }
    }};
}

mod admin;
mod auth;
mod doctor;
mod grpc;
mod receiver;
mod server;

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use router::Config;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(version, about = "A stateless router for LLM and agent traces")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

/// `--config`: the file; without it `OPENSPANS_DESTINATIONS` (`name=url,name=url`) routes
/// everything to those OTLP/HTTP endpoints for senders with `OPENSPANS_KEY`, else
/// `/etc/openspans/config.yaml`.
#[derive(clap::Args)]
struct Source {
    #[arg(long, short, env = "OPENSPANS_CONFIG")]
    config: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Command {
    /// Receive spans and deliver them to every destination their routes name.
    Run(Source),
    /// Validate a config file and exit (0: valid). With --probe, also send each destination an empty export.
    Check {
        #[command(flatten)]
        source: Source,
        #[arg(long)]
        probe: bool,
    },
    /// Route one span offline (OTLP JSON): the routes it matches and what each destination would get.
    Test {
        #[command(flatten)]
        source: Source,
        /// A file with an OTLP/JSON trace export (`-`: standard input).
        span: PathBuf,
    },
    /// Report what your agent sends: calls, cost, and the fields that carry prompts or personal
    /// data. Never prints a value.
    Doctor {
        /// A file with an OTLP/JSON trace export (`-`: standard input). Without it, receives OTLP
        /// on 127.0.0.1:4318 and :4317 until Ctrl-C.
        trace: Option<PathBuf>,
    },
    /// List the destination presets and the fields each takes.
    Presets,
    /// Print the version.
    Version,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli.command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // (an error names the setting and the reference, never a value)
            eprintln!("error: {e:#}");
            ExitCode::from(2)
        }
    }
}

/// The config `source` names, its text, and the file it is reloaded from (none: env quick start).
fn load(source: Source) -> Result<(Config, String, Option<PathBuf>)> {
    let quick = std::env::var("OPENSPANS_DESTINATIONS").ok();
    match (source.config, quick) {
        (None, Some(spec)) => {
            let text = quick_start(&spec)?;
            let cfg = Config::parse(&text, &|n| std::env::var(n).ok())?;
            // (it listens on every interface and has no setting to listen on fewer: inside a
            // container a laptop and the internet look the same, so open, it is an open relay)
            ensure!(
                cfg.ingest.auth.mode != router::config::AuthMode::None,
                "{}: not set. The quick start listens on every interface, so without a key anyone who finds it sends spans through it to your destinations. Set one (openssl rand -hex 32) and send `Authorization: Bearer <key>`, or use a config file for open ingest",
                router::config::KEY_ENV
            );
            Ok((cfg, text, None))
        }
        (path, _) => {
            let path = path.unwrap_or_else(|| "/etc/openspans/config.yaml".into());
            let (cfg, text) = server::load(&path)?;
            Ok((cfg, text, Some(path)))
        }
    }
}

/// `langfuse=https://…,jaeger=http://jaeger:4318` as a config that routes everything to them.
fn quick_start(spec: &str) -> Result<String> {
    let mut destinations = serde_json::Map::new();
    // (errors name the item's place, never its text: a URL may hold a credential or a token)
    let items = spec.split(',').map(str::trim).filter(|i| !i.is_empty());
    for (n, item) in items.enumerate() {
        let n = n + 1;
        let (name, url) = item
            .split_once('=')
            .with_context(|| format!("OPENSPANS_DESTINATIONS: item {n} is not name=url"))?;
        let name = name.trim().to_ascii_lowercase();
        if name.is_empty()
            || name.len() > 64
            || !name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        {
            bail!(
                "OPENSPANS_DESTINATIONS: item {n}: a name of 1 to 64 of a-z, 0-9, _ and - before the ="
            );
        }
        destinations.insert(
            name,
            serde_json::json!({"preset": "otel_collector", "url": url.trim(),
                // (only what is not public needs it: http, or a private address)
                "allow_private": router::net::url_allowed(url.trim(), false).is_err()}),
        );
    }
    if destinations.is_empty() {
        bail!("OPENSPANS_DESTINATIONS: no name=url");
    }
    let to: Vec<_> = destinations.keys().cloned().collect();
    Ok(
        serde_json::json!({"destinations": destinations, "routing": {"default": {"to": to}}})
            .to_string(),
    )
}

/// The spans of the OTLP/JSON export in `path` (`-`: standard input).
fn read_spans(path: &std::path::Path) -> Result<Vec<otlp::Span>> {
    let body = match path.to_str() {
        Some("-") => std::io::read_to_string(std::io::stdin())?,
        _ => {
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?
        }
    };
    let spans = otlp::decode_json::<otlp::Span>(body.as_bytes())
        .map_err(|why| anyhow::anyhow!("{}: {why}", path.display()))?;
    Ok(spans.records)
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?)
}

fn run(command: Command) -> Result<()> {
    match command {
        Command::Version => {
            println!("openspans {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Command::Presets => {
            for p in router::sink::presets() {
                println!(
                    "{} ({})\n    needs: {}",
                    p.name,
                    p.kind,
                    p.required.join(", ")
                );
                if p.map != router::map::Mapping::None {
                    println!(
                        "    map: {}",
                        serde_json::to_value(p.map)?.as_str().unwrap_or_default()
                    );
                }
                let status = if let Some(rest) = p.verified.strip_prefix("verified ") {
                    format!("verified ({rest})")
                } else if let Some(rest) = p.verified.strip_prefix("unverified as of ") {
                    format!("unverified (as of {rest})")
                } else if let Some(rest) = p.verified.strip_prefix("unverified ") {
                    format!("unverified ({rest})")
                } else {
                    // (an older preset description: treat it as verified unless it says otherwise)
                    let unverified = p.verified.contains("unverified")
                        || p.verified.contains("to verify")
                        || p.verified.contains("not checked")
                        || p.verified.contains("from memory")
                        || p.verified.contains("from the vendor's docs")
                        || p.verified.contains("fake receiver");
                    if unverified {
                        format!("unverified ({})", p.verified)
                    } else {
                        format!("verified ({})", p.verified)
                    }
                };
                println!("    verified: {status}");
                println!("    docs: {}", p.docs);
            }
            Ok(())
        }
        Command::Check { source, probe } => {
            // (the config's warnings only: a sink's may quote a path, a client library's a token)
            tracing_subscriber::fmt()
                .with_env_filter("router::config=warn")
                .with_writer(std::io::stderr)
                .with_ansi(false)
                .log_internal_errors(false)
                .with_target(false)
                .without_time()
                .init();
            let (cfg, _, path) = load(source)?;
            println!(
                "{}: ok ({} destinations, {} routes)",
                path.as_deref()
                    .map_or("quick start".into(), |p| p.display().to_string()),
                cfg.destinations.len(),
                cfg.routing.routes.len()
            );
            match probe {
                true => runtime()?.block_on(probe_all(&cfg)),
                false => Ok(()),
            }
        }
        Command::Test { source, span } => {
            let (cfg, _, _) = load(source)?;
            let spans = read_spans(&span)?;
            let rules = cfg.routing.compile(&cfg.transforms);
            let maps = router::pipeline::maps(&cfg);
            let out = router::pipeline::explain(&rules, &maps, &spans);
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(())
        }
        Command::Doctor { trace } => doctor::run(trace.as_deref()),
        Command::Run(source) => {
            tracing_subscriber::fmt()
                .json()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| "info".into()),
                )
                .init();
            let (cfg, text, path) = load(source)?;
            runtime()?.block_on(server::run(cfg, text, path, router::Router::new))
        }
    }
}

/// An empty export to each destination: what it answers and how fast. A destination that does
/// not answer, or refuses the key or the path, fails the check.
async fn probe_all(cfg: &Config) -> Result<()> {
    let mut failed = vec![];
    for (name, d) in &cfg.destinations {
        let sink = router::sink::build(d)?;
        let (status, took) = router::pipeline::probe(sink.as_ref()).await;
        let ms = took.as_millis();
        match status {
            Some(s) => println!("{name}: HTTP {s} in {ms} ms"),
            None => println!("{name}: no answer in {ms} ms"),
        }
        if matches!(status, None | Some(401 | 403 | 404 | 500..)) {
            failed.push(name.as_str());
        }
    }
    match failed.is_empty() {
        true => Ok(()),
        false => bail!("not reachable or not accepted: {}", failed.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Why: a URL pasted without its name can hold a credential or token; the error says which item
    /// is wrong, never what it holds.
    #[test]
    fn a_quick_start_error_never_quotes_the_value() {
        for bad in [
            "https://user:pw0rd@host.example.com/x",
            "https://host.example.com/x?apikey=SECRETVAL",
            "ok=http://h:1,https://u:pw0rd@h/y",
        ] {
            let e = quick_start(bad)
                .and_then(|t| Config::parse(&t, &|_| None).map(drop))
                .unwrap_err();
            let e = format!("{e:#}");
            assert!(
                !e.contains("pw0rd") && !e.contains("SECRETVAL") && !e.contains("apikey"),
                "{bad}: {e}"
            );
        }
    }

    /// Why: the quick start routes everything to the named endpoints and is a valid config.
    #[test]
    fn the_quick_start_routes_everything_to_each_destination() {
        let text = quick_start(
            "Langfuse=https://lf.example.com/api/public/otel/v1/traces, jaeger=http://jaeger:4318",
        )
        .unwrap();
        let cfg = Config::parse(&text, &|_| None).unwrap();
        assert_eq!(
            cfg.destinations.keys().collect::<Vec<_>>(),
            ["jaeger", "langfuse"]
        );
        assert_eq!(
            cfg.destinations["jaeger"].target().unwrap().url,
            "http://jaeger:4318/v1/traces"
        );
        assert!(!cfg.destinations["langfuse"].allow_private);
        assert!(cfg.destinations["jaeger"].allow_private);
        for bad in ["", "nourl", "a=http://x,b"] {
            assert!(quick_start(bad).is_err(), "{bad:?}");
        }
    }
}
