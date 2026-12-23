//! `pgwire_trace`: render a captured PostgreSQL message stream.
//!
//! Reads a capture from stdin or a file and prints one trace line per framed
//! message. Startup packets are identified by their leading length field.

use std::collections::BTreeSet;
use std::io::Read;

use rusty_pgwire::{Direction, ProtocolTracer, TraceFilter, TraceItem, TracedError, render_trace};

const USAGE: &str = "\
usage: pgwire_trace [--direction frontend|backend] [--filter TAGS] [FILE]

  --direction  stream direction (default: frontend)
  --filter     comma-separated message tags, for example Q,P,B or 0x51
  FILE         capture file; stdin is read when omitted
";

fn main() {
    if let Err(error) = run() {
        eprintln!("pgwire_trace: {error}");
        std::process::exit(2);
    }
}

fn run() -> Result<(), String> {
    let mut direction = Direction::Frontend;
    let mut filter = TraceFilter::new();
    let mut file = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--direction" => {
                let value = args.next().ok_or("--direction needs a value")?;
                direction = Direction::parse(&value)
                    .ok_or_else(|| format!("unknown direction {value:?}"))?;
            }
            "--filter" => {
                let value = args.next().ok_or("--filter needs a value")?;
                filter = filter.with_tags(parse_tags(&value)?);
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                return Ok(());
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option {other:?}"));
            }
            other => {
                if file.is_some() {
                    return Err("only one input file may be given".to_owned());
                }
                file = Some(other.to_owned());
            }
        }
    }

    let data = match file {
        Some(path) => std::fs::read(&path).map_err(|error| format!("{path}: {error}"))?,
        None => {
            let mut data = Vec::new();
            std::io::stdin()
                .read_to_end(&mut data)
                .map_err(|error| error.to_string())?;
            data
        }
    };

    let tracer = ProtocolTracer::new(data, direction).with_filter(filter);
    let mut messages = Vec::new();
    for event in tracer {
        match event {
            Ok(TraceItem::Message(message)) => messages.push(message),
            Ok(TraceItem::Incomplete { needed }) => {
                eprintln!("pgwire_trace: incomplete message: {needed} more byte(s) needed");
            }
            Err(TracedError::BadLength) => return Err("bad message length".to_owned()),
        }
    }
    print!("{}", render_trace(&messages));
    Ok(())
}

fn parse_tags(value: &str) -> Result<BTreeSet<u8>, String> {
    let mut tags = BTreeSet::new();
    for token in value.split(',') {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        let tag = if token.len() == 1 {
            token.as_bytes()[0]
        } else if let Some(hex) = token.strip_prefix("0x") {
            u8::from_str_radix(hex, 16).map_err(|_| format!("invalid tag {token:?}"))?
        } else {
            token
                .parse::<u8>()
                .map_err(|_| format!("invalid tag {token:?}"))?
        };
        tags.insert(tag);
    }
    Ok(tags)
}
