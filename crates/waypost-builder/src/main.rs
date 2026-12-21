//! waypost-builder: turns the sources of a region into one waypost index file.
//!
//! `prepare` downloads the sources of the region file into the region
//! database, `build` makes the index from that database. `scripts/build-index.sh`
//! runs both, and publishes the index when a storage is set.

mod areas;
mod build;
mod database;
mod extra;
mod landmarks;
mod prepare;
mod publish;
mod region;
mod sources;
mod streets;
mod tags;
mod time;

use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use waypost_core::format::BuildSettings;
use waypost_core::model::{NameTable, StringTable};

use crate::database::DatabaseArgs;
use crate::region::{Region, RegionArgs};

#[derive(Parser)]
#[command(
    version,
    about = "Prepares the sources of a region and builds a waypost index from them"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Bring the region database to what the region file asks for. Downloads
    /// only what is new or has another address.
    Prepare {
        #[command(flatten)]
        region: RegionArgs,
        #[command(flatten)]
        db: DatabaseArgs,
        /// Also ask the origins for newer data, and download what is newer.
        #[arg(long)]
        refresh: bool,
    },
    /// Build the index from the region database, without network.
    Build {
        #[command(flatten)]
        region: RegionArgs,
        #[command(flatten)]
        db: DatabaseArgs,
        /// Output index file.
        #[arg(long, value_name = "INDEX")]
        out: PathBuf,
        /// Street grid cell side in degrees.
        #[arg(long, default_value_t = build::STREET_CELL)]
        street_cell: f64,
        /// Admin grid cell side in degrees.
        #[arg(long, default_value_t = build::ADMIN_CELL)]
        admin_cell: f64,
    },
    /// Show what the region database holds.
    Show {
        #[command(flatten)]
        db: DatabaseArgs,
    },
    /// Check the settings and print their hash: the same hash gives the same
    /// index from the same downloads.
    SettingsId {
        #[command(flatten)]
        region: RegionArgs,
    },
    /// Publish a finished index as a new version in the storage and print the
    /// version.
    Publish {
        index: PathBuf,
        /// Hash of the settings, stored with the version.
        #[arg(long, value_name = "ID")]
        settings_id: String,
        #[command(flatten)]
        storage: publish::StorageArgs,
    },
    /// Print `<version> <settings_id>` of the latest version of this index
    /// format in the storage, nothing when there is none.
    Published {
        #[command(flatten)]
        storage: publish::StorageArgs,
    },
}

/// Shared tables every pass writes into.
#[derive(Default)]
pub struct Tables {
    pub strings: StringTable,
    pub names: NameTable,
    pub langs: Vec<String>,
}

fn open(path: &Path) -> Result<BufReader<File>> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    Ok(BufReader::with_capacity(1 << 20, file))
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Prepare {
            region,
            db,
            refresh,
        } => prepare::run(&Region::load(&region)?, &db.dir(), refresh),
        Command::Build {
            region,
            db,
            out,
            street_cell,
            admin_cell,
        } => {
            let region = Region::load(&region)?;
            let settings = BuildSettings {
                street_cell: (street_cell * 1e7).round() as i32,
                admin_cell: (admin_cell * 1e7).round() as i32,
                langs: region.languages.clone(),
            };
            build::run(&region, &db.dir(), &out, settings)
        }
        Command::Show { db } => database::show(&db.dir()),
        Command::SettingsId { region } => {
            println!("{}", Region::load(&region)?.settings_id()?);
            Ok(())
        }
        Command::Publish {
            index,
            settings_id,
            storage,
        } => publish::publish(&storage, &index, &settings_id),
        Command::Published { storage } => publish::print_published(&storage),
    }
}
