use std::io::IsTerminal;
use std::process::ExitCode;

use clap::Parser;

use clobscan::report::{Style, render_json, render_terminal};
use clobscan::{Options, analyze};

const ABOUT: &str = "Polymarket wallet P&L, rebuilt from fills, reconciled to the site";

const HELP: &str = "\
{name} {version} — {about}

USAGE
  clobscan <wallet>            0x proxy address · signer EOA · Polymarket username

FLAGS
{options}

EXAMPLES
  $ clobscan Future-Tarot-Trader
  $ clobscan 0x1160696549a6e3e5d9b4a7ccaed0403902307d8a --full
  $ clobscan Future-Tarot-Trader --json > tarot.json
";

#[derive(Parser)]
#[command(
    version,
    about = ABOUT,
    arg_required_else_help = true,
    help_template = HELP,
    disable_help_flag = true,
    disable_version_flag = true
)]
struct Cli {
    /// 0x proxy address, signer EOA, or Polymarket username
    wallet: String,

    /// every table clobscan computes — evidence, venue, path, coverage prose
    #[arg(long)]
    full: bool,

    /// full machine-readable report on stdout
    #[arg(long)]
    json: bool,

    /// cross-check a sample of fills against Polygon receipts (~20s extra)
    #[arg(long)]
    verify: bool,

    /// ignore the local cache and refetch everything from the venue
    #[arg(long)]
    refresh: bool,

    /// this screen
    #[arg(short = 'h', long = "help", action = clap::ArgAction::Help)]
    help: Option<bool>,

    /// which build this is
    #[arg(short = 'V', long = "version", action = clap::ArgAction::Version)]
    version: Option<bool>,
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let opts = Options {
        verify: cli.verify,
        // Progress is drawn on stderr only when stderr is a terminal, so a
        // pipe is already silent and there is nothing left for a quiet flag
        // to do. JSON silences it outright because a report that is going to
        // be read by a machine should not race a ticker for the same run.
        quiet: cli.json,
        cold: cli.refresh,
        rpc_url: std::env::var("CLOBSCAN_RPC_URL")
            .ok()
            .filter(|u| !u.is_empty()),
    };
    match analyze(&cli.wallet, &opts).await {
        Ok(analysis) => {
            if cli.json {
                #[allow(clippy::expect_used)]
                let text = serde_json::to_string_pretty(&render_json(&analysis))
                    .expect("report serialization is infallible");
                println!("{text}");
            } else {
                let color =
                    std::env::var_os("NO_COLOR").is_none() && std::io::stdout().is_terminal();
                print!(
                    "{}",
                    render_terminal(
                        &analysis,
                        &Style {
                            color,
                            full: cli.full
                        }
                    )
                );
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("clobscan: {err:#}");
            ExitCode::FAILURE
        }
    }
}
