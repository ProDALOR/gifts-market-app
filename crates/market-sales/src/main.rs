use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use market_gifts::{CollectionId, CurrencyId};

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print up to 100 recent sales as JSON lines using the app connection.
    Recent {
        collection: String,
        currency: String,
    },
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Recent {
            collection,
            currency,
        } => {
            let pool = market_sales::pool_from_env()?
                .context("set MARKET_CLICKHOUSE_PASSWORD for sales")?;
            for sale in market_sales::recent(
                &pool,
                &CollectionId::new(collection)?,
                &CurrencyId::new(currency)?,
            )
            .await?
            {
                println!("{}", serde_json::to_string(&sale)?);
            }
        }
    }
    Ok(())
}
