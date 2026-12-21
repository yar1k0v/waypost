//! Publishing the index to S3-compatible storage (`--publish`, `--print-published`).

use std::path::Path;

use anyhow::{Context, Result, bail};
use clap::Args;
use waypost_store::{Address, Latest, Storage};

/// Where the versions live and how many to keep. An empty text counts as not set.
#[derive(Args)]
pub struct StorageArgs {
    /// Storage location, s3://bucket/prefix. Credentials come from the AWS_*
    /// environment variables.
    #[arg(
        long,
        env = "WAYPOST_STORAGE",
        value_name = "ADDRESS",
        hide_env_values = true
    )]
    storage: Option<String>,
    /// A version that clean-up never removes (the one a server is told to serve).
    #[arg(
        long,
        env = "WAYPOST_INDEX_VERSION",
        value_name = "VERSION",
        hide_env_values = true
    )]
    index_version: Option<String>,
    /// Versions to keep per index format, at least 1 (default 3).
    #[arg(
        long,
        env = "WAYPOST_KEEP_VERSIONS",
        value_name = "N",
        hide_env_values = true
    )]
    keep_versions: Option<String>,
}

fn set(text: &Option<String>) -> Option<&str> {
    text.as_deref().map(str::trim).filter(|t| !t.is_empty())
}

fn open(args: &StorageArgs) -> Result<Storage> {
    let Some(address) = Address::parse(set(&args.storage).unwrap_or(""))? else {
        bail!("no storage is set: give --storage or WAYPOST_STORAGE (s3://bucket/prefix)");
    };
    Ok(Storage::open(&address)?)
}

fn keep(args: &StorageArgs) -> Result<u32> {
    match set(&args.keep_versions) {
        None => Ok(3),
        Some(n) => match n.parse::<u32>() {
            Ok(n) if n >= 1 => Ok(n),
            _ => {
                bail!("--keep-versions (WAYPOST_KEEP_VERSIONS) must be a whole number, at least 1")
            }
        },
    }
}

/// Uploads `index` as a new version and prints its name; warnings go to stderr.
pub fn publish(args: &StorageArgs, index: &Path, settings_id: &str) -> Result<()> {
    let keep = keep(args)?;
    let storage = open(args)?;
    let published = storage
        .publish(index, settings_id, keep, set(&args.index_version))
        .with_context(|| format!("publishing {}", index.display()))?;
    for w in &published.warnings {
        eprintln!("warning: {w}");
    }
    println!("{}", published.version);
    Ok(())
}

/// Prints `<version> <settings_id>` of the latest version, or nothing. A
/// latest version that a server could not use (info file that does not parse,
/// index file missing or of another size) is a warning on stderr and prints
/// nothing, so the prepare run publishes a new version. A storage that cannot
/// be read is an error.
pub fn print_published(args: &StorageArgs) -> Result<()> {
    let storage = open(args)?;
    match storage.latest_checked().context("reading the storage")? {
        Latest::None => {}
        Latest::Usable(version, info) => println!("{version} {}", info.settings_id),
        Latest::Damaged { version, reason } => {
            eprintln!("warning: the latest version {version} is not usable: {reason}");
        }
    }
    Ok(())
}
