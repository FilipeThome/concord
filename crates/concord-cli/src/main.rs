//! `concord`: index, declare, extend, heartbeat, release, status, why, query,
//! verify, mcp, git hooks, the agent skill and language packs.
//!
//! Exit status: 0 on success, 2 when the answer is "no" (a blocked intent, a
//! failed verification, a rejected commit), 1 on errors.

mod hooks;
mod lang;
mod skill;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use concord_core::{ChangeKind, Intent, Verdict, WriteDecl};
use concord_mcp::ops::{ExtendRequest, QueryKind, QueryRequest, Repo};
use concord_mcp::server;
use concord_verify::VerifyRequest;
use serde::Serialize;
use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "concord",
    version,
    about = "Semantic admission control for parallel coding agents"
)]
struct Cli {
    /// Repository to operate on (default: the current directory).
    #[arg(long, global = true, value_name = "DIR")]
    repo: Option<PathBuf>,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Build or update the code graph.
    Index {
        /// Revision to index (default: HEAD).
        #[arg(long)]
        rev: Option<String>,
    },
    /// Submit an intent: admit, admit_with_warning or block.
    Declare {
        /// Intent as a JSON file, or `-` for standard input.
        intent: String,
    },
    /// Add symbols to an active intent.
    Extend {
        #[arg(long, env = "CONCORD_LEASE")]
        lease: String,
        /// A write as `<symbol>=<body|contract|add|delete|rename>`.
        #[arg(long = "write", value_name = "SYMBOL=CHANGE")]
        writes: Vec<String>,
        /// A symbol whose contract the work relies on.
        #[arg(long = "read", value_name = "SYMBOL")]
        reads: Vec<String>,
    },
    /// Renew a lease.
    Heartbeat {
        #[arg(long, env = "CONCORD_LEASE")]
        lease: String,
        /// New time to live in seconds (default: the intent's).
        #[arg(long)]
        ttl: Option<u64>,
    },
    /// End an intent, merged or abandoned.
    Release {
        #[arg(long, env = "CONCORD_LEASE")]
        lease: String,
    },
    /// Active leases and the queue.
    Status,
    /// Who holds a symbol, and why.
    Why { symbol: String },
    /// Explain the graph.
    Query {
        #[arg(value_enum)]
        kind: Kind,
        symbol: String,
        #[arg(long)]
        rev: Option<String>,
        /// Hop limit for `closure`.
        #[arg(long)]
        hops: Option<usize>,
    },
    /// Merge-time check of a branch.
    Verify {
        #[arg(long)]
        branch: String,
        /// Branch to merge into (default: verify.target in concord.toml).
        #[arg(long)]
        target: Option<String>,
        #[arg(long, env = "CONCORD_LEASE")]
        lease: Option<String>,
        #[arg(long, env = "CONCORD_TOKEN")]
        token: Option<u64>,
        /// Release the lease when the check passes.
        #[arg(long)]
        release: bool,
        /// Run the selected tests through verify.test_command.
        #[arg(long)]
        run_tests: bool,
    },
    /// Serve the six operations as MCP tools over stdio.
    Mcp,
    /// Manage git hooks.
    Hooks {
        #[command(subcommand)]
        action: HooksCmd,
    },
    /// Manage the agent skill that teaches coding agents to use Concord.
    Skill {
        #[command(subcommand)]
        action: SkillCmd,
    },
    /// Entry points called by the installed git hooks.
    Hook {
        #[command(subcommand)]
        which: HookCmd,
    },
    /// Manage language packs: tree-sitter grammars pinned in concord.toml.
    Lang {
        #[command(subcommand)]
        action: LangCmd,
    },
    /// Internal: parses files of one language pack for a concord process.
    #[command(hide = true)]
    PackWorker {
        #[arg(long)]
        name: String,
        #[arg(long)]
        grammar: PathBuf,
        #[arg(long)]
        tags: PathBuf,
        /// SHA-256 the grammar's bytes must have when the worker reads them.
        #[arg(long)]
        grammar_sha256: String,
        /// SHA-256 the tags query's bytes must have when the worker reads them.
        #[arg(long)]
        tags_sha256: String,
    },
}

#[derive(Subcommand)]
enum LangCmd {
    /// Pin a built-in pack, or a custom one with --grammar, --tags and --ext,
    /// in the work-tree concord.toml. Inert until committed on the policy ref.
    Add {
        name: String,
        /// `https` URL of the grammar compiled to WebAssembly (custom pack).
        #[arg(long, value_name = "URL", requires_all = ["tags", "extensions"])]
        grammar: Option<String>,
        /// `https` URL of the tags query (custom pack).
        #[arg(long, value_name = "URL", requires_all = ["grammar", "extensions"])]
        tags: Option<String>,
        /// File extension the pack claims, with the dot (custom pack).
        #[arg(long = "ext", value_name = ".EXT", requires_all = ["grammar", "tags"])]
        extensions: Vec<String>,
        /// Take a built-in pack's files from DIR, named by their SHA-256,
        /// instead of downloading them.
        #[arg(long, value_name = "DIR", conflicts_with = "grammar")]
        from: Option<PathBuf>,
    },
    /// Install every pack pinned at the policy ref into the verified cache.
    Sync {
        /// Take the files from DIR, named by their SHA-256; no network.
        #[arg(long, value_name = "DIR")]
        from: Option<PathBuf>,
    },
    /// Built-in packs, and pinned packs with whether they are installed.
    List,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum Kind {
    Resolve,
    Callers,
    Callees,
    Closure,
    Holders,
}

#[derive(Subcommand)]
enum HooksCmd {
    /// Install pre-commit and pre-push hooks.
    Install {
        /// Replace hooks that Concord did not write.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum SkillCmd {
    /// Install the skill into `.agents/skills` and `.claude/skills`.
    Install {
        /// Install under the home directory, for every repository.
        #[arg(long, conflicts_with = "agents_md")]
        global: bool,
        /// Skills directory to write `concord/` into, instead of the defaults.
        /// A relative path is taken from the current directory.
        #[arg(long = "dir", value_name = "SKILLS_DIR", conflicts_with = "global")]
        dirs: Vec<PathBuf>,
        /// Also write the rules into the repository's AGENTS.md.
        #[arg(long)]
        agents_md: bool,
        /// Replace files that Concord did not write.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum HookCmd {
    PreCommit,
    PrePush,
}

fn print<T: Serialize>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn parse_write(text: &str) -> Result<WriteDecl> {
    let (symbol, change) = text
        .rsplit_once('=')
        .with_context(|| format!("`{text}`: expected <symbol>=<change>"))?;
    let change: ChangeKind = serde_json::from_value(change.into())
        .with_context(|| format!("`{change}`: expected body, contract, add, delete or rename"))?;
    Ok(WriteDecl {
        symbol: symbol.to_string(),
        change,
    })
}

const NO: u8 = 2;

fn run(cli: Cli) -> Result<u8> {
    let dir = match cli.repo {
        Some(d) => d,
        None => std::env::current_dir()?,
    };
    // Installing the skill needs no index and, with --global or --dir, no
    // repository.
    let command = match cli.command {
        Cmd::Skill {
            action:
                SkillCmd::Install {
                    global,
                    dirs,
                    agents_md,
                    force,
                },
        } => {
            let options = skill::Options {
                global,
                dirs,
                agents_md,
                force,
            };
            print(&skill::install(&dir, &options)?)?;
            return Ok(0);
        }
        // The worker never opens the repository, and the `lang` commands are
        // how a pinned pack gets installed, which opening the repository
        // requires.
        Cmd::PackWorker {
            name,
            grammar,
            tags,
            grammar_sha256,
            tags_sha256,
        } => {
            let grammar = lang::Pinned {
                path: &grammar,
                sha256: &grammar_sha256,
            };
            let tags = lang::Pinned {
                path: &tags,
                sha256: &tags_sha256,
            };
            lang::worker(&name, grammar, tags)?;
            return Ok(0);
        }
        Cmd::Lang { action } => {
            match action {
                LangCmd::Add {
                    name,
                    grammar,
                    tags,
                    extensions,
                    from,
                } => print(&lang::add(
                    &dir,
                    &lang::AddOptions {
                        name,
                        grammar,
                        tags,
                        extensions,
                        from,
                    },
                )?)?,
                LangCmd::Sync { from } => print(&lang::sync(&dir, from.as_deref())?)?,
                LangCmd::List => print(&lang::list(&dir)?)?,
            }
            return Ok(0);
        }
        other => other,
    };
    let mut repo = Repo::open_with(&dir, lang::pack_config()?)?;
    let blocked = |v: &Verdict| if v.is_block() { NO } else { 0 };
    Ok(match command {
        Cmd::Index { rev } => {
            print(&repo.index(rev.as_deref())?)?;
            0
        }
        Cmd::Declare { intent } => {
            let text = if intent == "-" {
                let mut s = String::new();
                std::io::stdin().read_to_string(&mut s)?;
                s
            } else {
                std::fs::read_to_string(&intent).with_context(|| intent.clone())?
            };
            let intent: Intent = serde_json::from_str(&text).context("invalid intent")?;
            let out = repo.declare(&intent)?;
            print(&out)?;
            blocked(&out.verdict)
        }
        Cmd::Extend {
            lease,
            writes,
            reads,
        } => {
            if writes.is_empty() && reads.is_empty() {
                bail!("nothing to add: pass --write or --read");
            }
            let writes = writes
                .iter()
                .map(|w| parse_write(w))
                .collect::<Result<Vec<_>>>()?;
            let out = repo.extend(&ExtendRequest {
                lease_id: lease,
                writes,
                reads,
            })?;
            print(&out)?;
            blocked(&out.verdict)
        }
        Cmd::Heartbeat { lease, ttl } => {
            print(&repo.heartbeat(&lease, ttl)?)?;
            0
        }
        Cmd::Release { lease } => {
            print(&repo.release(&lease)?)?;
            0
        }
        Cmd::Status => {
            print(&repo.status()?)?;
            0
        }
        Cmd::Why { symbol } => {
            print(&repo.query(&QueryRequest {
                kind: QueryKind::Holders,
                symbol,
                rev: None,
                hops: None,
            })?)?;
            0
        }
        Cmd::Query {
            kind,
            symbol,
            rev,
            hops,
        } => {
            let kind = match kind {
                Kind::Resolve => QueryKind::Resolve,
                Kind::Callers => QueryKind::Callers,
                Kind::Callees => QueryKind::Callees,
                Kind::Closure => QueryKind::Closure,
                Kind::Holders => QueryKind::Holders,
            };
            print(&repo.query(&QueryRequest {
                kind,
                symbol,
                rev,
                hops,
            })?)?;
            0
        }
        Cmd::Verify {
            branch,
            target,
            lease,
            token,
            release,
            run_tests,
        } => {
            let req = VerifyRequest {
                branch,
                target: target.unwrap_or_default(),
                lease,
                token,
                release,
                run_tests,
            };
            let report = repo.verify(&req)?;
            print(&report)?;
            if report.ok { 0 } else { NO }
        }
        Cmd::Mcp => {
            server::serve(&mut repo, std::io::stdin().lock(), std::io::stdout().lock())?;
            0
        }
        Cmd::Hooks {
            action: HooksCmd::Install { force },
        } => {
            print(&hooks::install(repo.root(), force)?)?;
            0
        }
        Cmd::Skill { .. } | Cmd::PackWorker { .. } | Cmd::Lang { .. } => {
            unreachable!("handled before the repository is opened")
        }
        Cmd::Hook {
            which: HookCmd::PreCommit,
        } => hooks::pre_commit(&mut repo)?,
        Cmd::Hook {
            which: HookCmd::PrePush,
        } => hooks::pre_push(&mut repo, std::io::stdin().lock())?,
    })
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("concord: {e:#}");
            ExitCode::from(1)
        }
    }
}
