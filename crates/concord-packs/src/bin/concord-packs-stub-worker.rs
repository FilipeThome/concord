//! Test support only: a worker that speaks the pack protocol without any
//! grammar. It stands in for `concord pack-worker` in the tests of this
//! crate and of the crates that wire packs in. The pack name selects what
//! it does, so a test needs no environment variable.
//!
//! Every start appends a line to `<grammar>.starts`, writes its arguments
//! to `<grammar>.args` and the port of a loopback listener to
//! `<grammar>.port`; the listener lives as long as the process, which lets
//! a test observe that the process is gone.

use concord_core::SymbolKind;
use concord_graph::{FileFacts, Symbol};
use concord_packs::{PROTOCOL_VERSION, Ready, Request, Response, read_frame, serve, write_frame};
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::net::TcpListener;
use std::process::ExitCode;
use std::thread::sleep;
use std::time::Duration;

/// Long enough to be "forever" for a test, short enough that a worker no
/// test killed does not outlive the test run by much.
const FOREVER: Duration = Duration::from_secs(120);

fn flag(args: &[String], name: &str) -> Option<String> {
    let at = args.iter().position(|a| a == name)?;
    args.get(at + 1).cloned()
}

/// One symbol named after the text, keyed under `prefix`.
fn facts(prefix: &str, text: &str) -> FileFacts {
    FileFacts {
        symbols: vec![Symbol {
            key: format!("{prefix}:{text}"),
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

fn ready(out: &mut impl Write) -> io::Result<()> {
    write_frame(
        out,
        &Ready {
            protocol: PROTOCOL_VERSION,
        },
    )
    .map_err(io::Error::other)
}

/// Waits for one request, so that what follows is an answer to it.
fn one_request(input: &mut impl io::Read) -> io::Result<()> {
    read_frame::<_, Request>(input)
        .map(|_| ())
        .map_err(io::Error::other)
}

fn run(args: &[String]) -> io::Result<()> {
    if args.get(1).map(String::as_str) != Some("pack-worker") {
        return Err(io::Error::other("expected `pack-worker`"));
    }
    let (Some(name), Some(grammar), Some(_tags)) = (
        flag(args, "--name"),
        flag(args, "--grammar"),
        flag(args, "--tags"),
    ) else {
        return Err(io::Error::other("expected --name, --grammar and --tags"));
    };
    let listener = TcpListener::bind("127.0.0.1:0")?;
    std::fs::write(
        format!("{grammar}.port"),
        listener.local_addr()?.port().to_string(),
    )?;
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(format!("{grammar}.starts"))?
        .write_all(b"start\n")?;
    // The arguments after `pack-worker`, one per line, for tests that
    // check what the client passes.
    std::fs::write(format!("{grammar}.args"), args[2..].join("\n"))?;

    let (mut input, mut out) = (io::stdin().lock(), io::stdout().lock());
    match name.as_str() {
        // Never becomes ready.
        "hang-startup" => sleep(FOREVER),
        // Ready, then silent on the first file.
        "hang" => {
            ready(&mut out)?;
            one_request(&mut input)?;
            sleep(FOREVER);
        }
        // Ready, then silent without ever reading its input.
        "deaf" => {
            ready(&mut out)?;
            sleep(FOREVER);
        }
        // Dies after half an answer.
        "exit-mid-frame" => {
            ready(&mut out)?;
            one_request(&mut input)?;
            out.write_all(&100u32.to_le_bytes())?;
            out.write_all(b"{\"f")?;
            out.flush()?;
        }
        // A well-formed frame that is not an answer.
        "garbage" => {
            ready(&mut out)?;
            one_request(&mut input)?;
            write_frame(&mut out, "this is not a response").map_err(io::Error::other)?;
            sleep(FOREVER);
        }
        // Bytes that are not a frame at all: the length is over the limit.
        "oversize" => {
            ready(&mut out)?;
            one_request(&mut input)?;
            out.write_all(&u32::MAX.to_le_bytes())?;
            out.flush()?;
            sleep(FOREVER);
        }
        // Text on stdout before the protocol, as a stray `println!` would.
        "chatty-startup" => {
            out.write_all(b"loading grammar...\n")?;
            out.flush()?;
            sleep(FOREVER);
        }
        "old-protocol" => {
            write_frame(&mut out, &Ready { protocol: 0 }).map_err(io::Error::other)?;
            sleep(FOREVER);
        }
        // Answers every file twice.
        "twice" => {
            ready(&mut out)?;
            while let Some(request) =
                read_frame::<_, Request>(&mut input).map_err(io::Error::other)?
            {
                for _ in 0..2 {
                    write_frame(&mut out, &Response::Facts(facts(&name, &request.text)))
                        .map_err(io::Error::other)?;
                }
            }
        }
        // A well-behaved worker: `fail` is refused, `crash` kills it,
        // `sleep` is never
        // answered, `forge` is answered with a symbol of another language,
        // anything else with one symbol.
        _ => serve(input, out, |request| match request.text.as_str() {
            "fail" => Response::Error("the stub refuses this file".into()),
            "crash" => std::process::exit(3),
            "sleep" => {
                sleep(FOREVER);
                Response::Error("the stub woke up".into())
            }
            "forge" => Response::Facts(facts("kotlin", "Forged")),
            text => Response::Facts(facts(&name, text)),
        })
        .map_err(io::Error::other)?,
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("concord-packs-stub-worker: {e}");
            ExitCode::FAILURE
        }
    }
}
