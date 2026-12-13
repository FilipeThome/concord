//! Test support only: stands in for `concord pack-worker` in the tests of
//! this crate, speaking the pack protocol without any grammar. Each file is
//! answered with one function named after its trimmed text, keyed under the
//! pack's name. Every start appends a line to `<grammar>.starts`, so a test
//! can tell whether a worker ran at all.

use concord_core::SymbolKind;
use concord_graph::{FileFacts, Symbol};
use concord_packs::{Response, serve};
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::process::ExitCode;

fn flag(args: &[String], name: &str) -> Option<String> {
    let at = args.iter().position(|a| a == name)?;
    args.get(at + 1).cloned()
}

fn facts(pack: &str, text: &str) -> FileFacts {
    FileFacts {
        symbols: vec![Symbol {
            key: format!("{pack}:{text}"),
            kind: SymbolKind::Function,
            fqn: text.to_owned(),
            name: text.to_owned(),
            container: None,
            contract_hash: "contract".into(),
            body_hash: "body".into(),
            arity: None,
            is_test: false,
            line: 1,
        }],
        ..Default::default()
    }
}

fn run(args: &[String]) -> io::Result<()> {
    if args.get(1).map(String::as_str) != Some("pack-worker") {
        return Err(io::Error::other("expected `pack-worker`"));
    }
    let (Some(name), Some(grammar)) = (flag(args, "--name"), flag(args, "--grammar")) else {
        return Err(io::Error::other("expected --name and --grammar"));
    };
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(format!("{grammar}.starts"))?
        .write_all(b"start\n")?;
    serve(io::stdin().lock(), io::stdout().lock(), |request| {
        Response::Facts(facts(&name, request.text.trim()))
    })
    .map_err(io::Error::other)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("concord-mcp-test-worker: {e}");
            ExitCode::FAILURE
        }
    }
}
