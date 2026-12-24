use std::path::PathBuf;
use std::str::FromStr;

use aetelier_ledger_x402::Signature;
use chrono::DateTime;
use clap::{Parser, Subcommand};

use crate::config::{DEFAULT_URL, NetworkName};

pub const TOPUP_STATES: [&str; 5] = ["open", "expired", "settling", "settled", "failed"];

fn timestamp(text: &str) -> Result<String, String> {
    let text = text.trim();
    DateTime::parse_from_rfc3339(text)
        .map(|_| text.to_string())
        .map_err(|e| format!("not an RFC 3339 time ({e})"))
}

fn signature(text: &str) -> Result<String, String> {
    let text = text.trim();
    Signature::from_str(text)
        .map(|_| text.to_string())
        .map_err(|_| "not a base58 transaction signature".to_string())
}

#[derive(Debug, Parser)]
#[command(
    name = "aetelier-ledger-cli",
    version,
    about = "Inspect Aetelier token balances and buy token bundles and 30-day passes with USDC over x402. Every result is one JSON object on stdout; the API key is read from AETELIER_API_KEY."
)]
pub struct Cli {
    #[arg(
        long,
        global = true,
        env = "AETELIER_URL",
        default_value = DEFAULT_URL,
        help = "Aetelier base URL"
    )]
    pub url: String,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    #[command(about = "List bundles, 30-day passes, card plans and prices")]
    Catalog,
    #[command(about = "Show whether USDC top-ups are operational, degraded or disabled")]
    Status,
    #[command(about = "Show your token balances and entitlements")]
    Balance,
    #[command(about = "Show your ledger history, newest first")]
    History {
        #[arg(long, help = "Entries per page")]
        limit: Option<i64>,
        #[arg(long, help = "Entries to skip")]
        offset: Option<i64>,
    },
    #[command(
        about = "Show your top-up limits: the rolling 24 h cap, what is committed and left, open intents and prepares left"
    )]
    Limits,
    #[command(about = "Buy a token bundle or a 30-day pass with USDC")]
    Buy {
        #[arg(help = "Bundle or pass id from catalog, for example data_5000 or pass_dev_30d")]
        sku: String,
        #[arg(
            long,
            env = "AETELIER_NETWORK",
            value_enum,
            help = "Network you expect to pay on"
        )]
        network: Option<NetworkName>,
        #[arg(
            long,
            env = "AETELIER_PAYER_KEYPAIR",
            help = "Payer keypair file (Solana CLI JSON)"
        )]
        keypair: Option<PathBuf>,
        #[arg(
            long,
            env = "AETELIER_RPC_URL",
            help = "Solana RPC for the USDC balance check"
        )]
        rpc_url: Option<String>,
        #[arg(long, help = "Buy without the confirmation prompt")]
        yes: bool,
        #[arg(long, default_value_t = 180, help = "Seconds to wait for settlement")]
        wait: u64,
    },
    #[command(about = "Show the receipt of a top-up")]
    Receipt {
        #[arg(help = "Memo printed by buy")]
        memo: String,
        #[arg(long, default_value_t = 0, help = "Seconds to wait for a final state")]
        wait: u64,
    },
    #[command(about = "List your top-ups, newest first")]
    Topups {
        #[arg(long, value_parser = TOPUP_STATES, help = "Only top-ups in this state")]
        state: Option<String>,
        #[arg(
            long,
            value_parser = clap::value_parser!(u32).range(1..=100),
            help = "Top-ups per page, 1 to 100; the server default is 20"
        )]
        limit: Option<u32>,
        #[arg(
            long,
            value_parser = timestamp,
            help = "Only top-ups created before this RFC 3339 time; pass next_before from the previous page"
        )]
        before: Option<String>,
        #[arg(
            long,
            value_parser = signature,
            conflicts_with_all = ["state", "limit", "before"],
            help = "Only the top-up paid by this transaction signature"
        )]
        signature: Option<String>,
    },
    #[command(about = "Show whether your API key is live, its id and when it expires")]
    Whoami,
    #[command(about = "Create a new payer keypair file readable only by you")]
    Keygen {
        #[arg(help = "Where to write the keypair; an existing file is never overwritten")]
        path: PathBuf,
    },
    #[command(about = "Show the payer address and, with --network, its USDC balance")]
    Address {
        #[arg(
            long,
            env = "AETELIER_PAYER_KEYPAIR",
            help = "Payer keypair file (Solana CLI JSON)"
        )]
        keypair: Option<PathBuf>,
        #[arg(
            long,
            env = "AETELIER_NETWORK",
            value_enum,
            help = "Network for the USDC balance"
        )]
        network: Option<NetworkName>,
        #[arg(
            long,
            env = "AETELIER_RPC_URL",
            help = "Solana RPC for the USDC balance"
        )]
        rpc_url: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{CommandFactory, FromArgMatches};

    #[test]
    fn the_command_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn buy_parses_flags_and_defaults() {
        let matches = Cli::command()
            .mut_arg("url", |arg| arg.env(None::<&'static str>))
            .try_get_matches_from([
                "aetelier-ledger-cli",
                "buy",
                "data_100",
                "--network",
                "devnet",
                "--keypair",
                "/k.json",
                "--yes",
            ])
            .unwrap();
        let cli = Cli::from_arg_matches(&matches).unwrap();
        assert_eq!(cli.url, DEFAULT_URL);
        match cli.command {
            Command::Buy {
                sku,
                network,
                keypair,
                yes,
                wait,
                ..
            } => {
                assert_eq!(sku, "data_100");
                assert_eq!(network, Some(NetworkName::Devnet));
                assert_eq!(keypair, Some(PathBuf::from("/k.json")));
                assert!(yes);
                assert_eq!(wait, 180);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn url_is_global_and_networks_are_closed() {
        let cli = Cli::try_parse_from([
            "aetelier-ledger-cli",
            "status",
            "--url",
            "http://127.0.0.1:9",
        ])
        .unwrap();
        assert_eq!(cli.url, "http://127.0.0.1:9");
        assert!(
            Cli::try_parse_from([
                "aetelier-ledger-cli",
                "buy",
                "data_100",
                "--network",
                "testnet"
            ])
            .is_err()
        );
        assert!(Cli::try_parse_from(["aetelier-ledger-cli", "balance", "--api-key", "k"]).is_err());
    }

    fn topups(args: &[&str]) -> Result<Command, clap::Error> {
        let mut argv = vec!["aetelier-ledger-cli", "topups"];
        argv.extend_from_slice(args);
        Cli::try_parse_from(argv).map(|cli| cli.command)
    }

    #[test]
    fn topups_takes_a_page_or_a_signature() {
        let page = topups(&[
            "--state",
            "settled",
            "--limit",
            "100",
            "--before",
            " 2026-11-28T10:00:00.123456+00:00 ",
        ])
        .unwrap();
        match page {
            Command::Topups {
                state,
                limit,
                before,
                signature,
            } => {
                assert_eq!(state.as_deref(), Some("settled"));
                assert_eq!(limit, Some(100));
                assert_eq!(before.as_deref(), Some("2026-11-28T10:00:00.123456+00:00"));
                assert_eq!(signature, None);
            }
            other => panic!("{other:?}"),
        }
        let sig = Signature::from([7u8; 64]).to_string();
        match topups(&["--signature", &sig]).unwrap() {
            Command::Topups { signature, .. } => assert_eq!(signature, Some(sig.clone())),
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            topups(&[]).unwrap(),
            Command::Topups {
                state: None,
                limit: None,
                before: None,
                signature: None
            }
        ));
        for bad in [
            &["--state", "refunded"][..],
            &["--state", "Settled"],
            &["--limit", "0"],
            &["--limit", "101"],
            &["--before", "yesterday"],
            &["--signature", "5Sig"],
            &["--signature", &sig, "--state", "settled"],
            &["--signature", &sig, "--before", "2026-11-28T10:00:00Z"],
        ] {
            assert!(topups(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn limits_and_whoami_take_no_arguments() {
        assert!(matches!(
            Cli::try_parse_from(["aetelier-ledger-cli", "limits"])
                .unwrap()
                .command,
            Command::Limits
        ));
        assert!(matches!(
            Cli::try_parse_from(["aetelier-ledger-cli", "whoami"])
                .unwrap()
                .command,
            Command::Whoami
        ));
        assert!(Cli::try_parse_from(["aetelier-ledger-cli", "whoami", "--key", "k"]).is_err());
    }
}
