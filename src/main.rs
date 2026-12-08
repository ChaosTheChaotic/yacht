// Macros must come before the mod lines
macro_rules! styled_eprintln {
    ($color:expr, $tag:literal, $($arg:tt)*) => {{
        let s = $color.on_default();
        eprintln!("{s}[{}]: {}{s:#}", $tag, format!($($arg)*));
    }};
}
macro_rules! error {
    ($($arg:tt)*) => {
        styled_eprintln!(clap::builder::styling::AnsiColor::Red, "ERR", $($arg)*)
    };
}
macro_rules! warn {
    ($($arg:tt)*) => {
        styled_eprintln!(clap::builder::styling::AnsiColor::Yellow, "WARN", $($arg)*)
    };
}

mod client;
mod osc52;
mod proto;
mod push;
mod server;
mod store;
mod watch;
mod wrap;

use clap::{
    Parser, Subcommand,
    builder::{
        Styles,
        styling::{AnsiColor, Effects},
    },
};
use proto::{Item, MAX_ENTRY, Request, Res, human};
use std::{
    io::{IsTerminal, Read, Write},
    os::unix::process::CommandExt,
    path::PathBuf,
    process::{Command, ExitCode, Stdio},
    sync::Arc,
};

const STYLES: Styles = Styles::styled()
    .header(AnsiColor::Yellow.on_default().effects(Effects::BOLD))
    .usage(AnsiColor::Yellow.on_default().effects(Effects::BOLD))
    .literal(AnsiColor::Green.on_default().effects(Effects::BOLD))
    .placeholder(AnsiColor::Cyan.on_default())
    .error(AnsiColor::Red.on_default().effects(Effects::BOLD))
    .valid(AnsiColor::Green.on_default())
    .invalid(AnsiColor::Yellow.on_default());

#[derive(Parser)]
#[command(version, about, arg_required_else_help = true, styles = STYLES)]
struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    #[command(about = "Run the daemon (sole owner of the database)")]
    Daemon {
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long, default_value_t = 10_000)]
        max_entries: usize,
        #[arg(
            long,
            default_value_t = 1024,
            help = "Cap on total stored (compressed) size of unpinned entries"
        )]
        max_mib: u64,
    },
    #[command(about = "Capture the Wayland clipboard (needs wl-clipboard)")]
    Watch,
    #[command(
        about = "Run a program (default $SHELL) on a PTY, capture its OSC 52 copies and push other copies into it"
    )]
    Wrap {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        cmd: Vec<String>,
    },
    #[command(about = "Store stdin as a new entry")]
    Copy {
        #[arg(long, help = "MIME type; sniffed when omitted")]
        mime: Option<String>,
        #[arg(long, default_value = "cli")]
        source: String,
    },
    #[command(about = "Write an entry (default: newest) to stdout")]
    Paste {
        id: Option<i64>,
        #[arg(long, help = "Print the MIME type instead of the data")]
        mime: bool,
        #[arg(
            short,
            long,
            value_name = "FILE",
            help = "Write the data to FILE instead of stdout"
        )]
        output: Option<PathBuf>,
        #[arg(long, help = "Write non-text data to a terminal anyway")]
        force: bool,
    },
    #[command(
        about = "Make an entry the live clipboard (wl-copy on Wayland; otherwise OSC 52 for text, and always the newest daemon entry)"
    )]
    Set {
        id: Option<i64>,
    },
    #[command(about = "List entries, newest first (TSV: id, pinned, mime, size, preview)")]
    List {
        #[arg(short = 'n', long, default_value_t = 50)]
        limit: u32,
        #[arg(long, default_value_t = 0)]
        offset: u32,
        #[arg(long)]
        pinned: bool,
    },
    #[command(about = "Regex-search text entries (Rust regex syntax), newest first")]
    Search {
        pattern: String,
        #[arg(short = 'n', long, default_value_t = 50)]
        limit: u32,
        #[arg(short = 'i', long)]
        ignore_case: bool,
        #[arg(short = 'F', long, help = "Treat the pattern as a literal string")]
        fixed: bool,
    },
    #[command(about = "Pick an entry interactively with yacht-pick (needs fzf)")]
    Pick {
        #[arg(
            long,
            help = "Load the choice into the live clipboard instead of printing it"
        )]
        set: bool,
    },
    #[command(about = "Protect an entry from eviction")]
    Pin {
        id: i64,
    },
    Unpin {
        id: i64,
    },
    #[command(about = "Delete one entry")]
    Del {
        id: i64,
    },
    #[command(about = "Delete everything")]
    Wipe {
        #[arg(long)]
        keep_pinned: bool,
    },
    #[command(about = "Show entry count and compression ratio")]
    Stats,
    #[command(
        about = "Run a program on a real terminal under yacht wrap, not on its pty (for programs that must own the VT)"
    )]
    Handoff {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        cmd: Vec<String>,
    },
}

fn main() -> ExitCode {
    match run(Args::parse().cmd) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            error!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn run(cmd: Cmd) -> Res<u8> {
    match cmd {
        Cmd::Daemon {
            data_dir,
            max_entries,
            max_mib,
        } => {
            let dir = data_dir
                .or_else(|| dirs::data_local_dir().map(|d| d.join("yacht")))
                .ok_or("no local data dir found; pass --data-dir")?;
            let cfg = store::Config {
                max_entries,
                max_bytes: max_mib << 20,
            };
            let hub = Arc::new(server::Hub::new(store::Store::open(&dir, cfg)?));
            server::serve(hub, &proto::sock_path())?;
        }
        Cmd::Watch => return watch::run(),
        Cmd::Wrap { cmd } => return Ok((wrap::run(cmd) & 0xff) as u8),
        Cmd::Copy { mime, source } => {
            let mut buf = Vec::new();
            std::io::stdin()
                .lock()
                .take(MAX_ENTRY + 1)
                .read_to_end(&mut buf)?;
            if buf.len() as u64 > MAX_ENTRY {
                return Err(format!("input exceeds the {} MiB limit", MAX_ENTRY >> 20).into());
            }
            if !buf.is_empty() {
                client::put(mime, &source, &buf)?;
            }
        }
        Cmd::Paste {
            id,
            mime,
            output,
            force,
        } => {
            let (resp, data) = client::call(&Request::Get { id }, &[])?;
            let ty = resp.mime.unwrap_or_default();
            let mut out = std::io::stdout().lock();
            if mime {
                writeln!(out, "{ty}")?;
            } else if let Some(path) = output {
                std::fs::write(path, &data)?;
            } else {
                // Pipes and files get the raw bytes. A terminal only gets
                // them on request
                if out.is_terminal() && !force && !store::is_text_mime(&ty) {
                    return Err(format!(
                        "entry is {ty} ({}); not writing binary to a terminal. \
                         Redirect it (> file), use -o FILE, or pass --force",
                        human(data.len() as u64)
                    )
                    .into());
                }
                out.write_all(&data)?;
            }
        }
        Cmd::Set { id } => {
            let (resp, data) = client::call(&Request::Get { id }, &[])?;
            set_clipboard(&resp.mime.unwrap_or_default(), &data)?;
        }
        Cmd::List {
            limit,
            offset,
            pinned,
        } => {
            let (resp, _) = client::call(
                &Request::List {
                    limit,
                    offset,
                    pinned,
                },
                &[],
            )?;
            print_items(&resp.items.unwrap_or_default());
        }
        Cmd::Search {
            pattern,
            limit,
            ignore_case,
            fixed,
        } => {
            let req = Request::Search {
                pattern,
                limit,
                icase: ignore_case,
                literal: fixed,
            };
            let (resp, _) = client::call(&req, &[])?;
            print_items(&resp.items.unwrap_or_default());
        }
        Cmd::Pick { set } => {
            let mut pick = Command::new("yacht-pick");
            if set {
                pick.arg("--set");
            }
            // exec only returns on failure
            return Err(format!("cannot run yacht-pick (is it on PATH?): {}", pick.exec()).into());
        }
        Cmd::Pin { id } => {
            client::call(&Request::Pin { id, pinned: true }, &[])?;
        }
        Cmd::Unpin { id } => {
            client::call(&Request::Pin { id, pinned: false }, &[])?;
        }
        Cmd::Del { id } => {
            client::call(&Request::Del { id }, &[])?;
        }
        Cmd::Wipe { keep_pinned } => {
            client::call(&Request::Wipe { keep_pinned }, &[])?;
        }
        Cmd::Stats => {
            let (resp, _) = client::call(&Request::Stats, &[])?;
            let s = resp.stats.unwrap_or_default();
            let ratio = if s.stored_bytes > 0 {
                s.raw_bytes as f64 / s.stored_bytes as f64
            } else {
                1.0
            };
            println!(
                "{} entries ({} pinned), {} raw -> {} stored ({ratio:.2}x)",
                s.entries,
                s.pinned,
                human(s.raw_bytes),
                human(s.stored_bytes)
            );
        }
        Cmd::Handoff { cmd } => return Ok((wrap::handoff(cmd) & 0xff) as u8)
    }
    Ok(0)
}

fn print_items(items: &[Item]) {
    let mut out = std::io::stdout().lock();
    for i in items {
        // Ignore write errors, since a closed pipe such as | head is normal
        let _ = writeln!(
            out,
            "{}\t{}\t{}\t{}\t{}",
            i.id,
            if i.pinned { "*" } else { " " },
            i.mime,
            human(i.size),
            i.preview
        );
    }
}

fn set_clipboard(mime: &str, data: &[u8]) -> Res<()> {
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        let mut child = Command::new("wl-copy")
            .args(["--type", mime])
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot run wl-copy: {e}"))?;
        child.stdin.take().ok_or("no stdin")?.write_all(data)?;
        child.wait()?; // wl-copy forks to the background once it has the data
        return Ok(());
    }
    // Without Wayland the daemons newest entry is the clipboard for everything
    // that talks to yacht, such as yacht paste, the nvim provider, the Qt
    // bridge and wrapped terminals. So make this entry the newest. Re-putting
    // identical bytes dedupes and bumps it. This is the only way to set an
    // image here, since OSC 52 carries text only
    client::put(Some(mime.to_string()), "set", data)?;
    if !store::is_text_mime(mime) {
        eprintln!(
            "note: {mime} cant go through OSC 52; it is now the newest yacht entry (yacht paste, nvim and the Qt bridge will use it)"
        );
        return Ok(());
    }
    let seq = osc52::encode(data);
    match std::fs::OpenOptions::new().write(true).open("/dev/tty") {
        Ok(mut tty) => tty.write_all(&seq)?,
        Err(_) => std::io::stdout().write_all(&seq)?,
    }
    Ok(())
}
