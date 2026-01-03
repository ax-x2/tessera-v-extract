use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use solana_account_decoder::UiAccountEncoding;
use solana_client::rpc_client::RpcClient;
use solana_client::rpc_config::{RpcAccountInfoConfig, RpcProgramAccountsConfig};
use solana_client::rpc_filter::{Memcmp, MemcmpEncodedBytes, RpcFilterType};
use solana_sdk::pubkey::Pubkey;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::str::FromStr;

const TESSERA_PROGRAM_ID: &str = "TessVdML9pBGgG9yGks7o4HewRaXVAMuoVj4x83GLQH";

#[derive(Debug, Serialize, Deserialize, Clone)]
struct VaultInfo {
    address: String,
    mint: String,
    token_name: String,
    owner: String,
    amount_raw: u64,
    decimals: u8,
    amount_ui: f64,
    lamports: u64,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct MarketInfo {
    address: String,
    data_length: usize,
    discriminator: String,
    lamports: u64,
    vault_references: Vec<VaultReference>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct VaultReference {
    offset: usize,
    vault_address: String,
    token_name: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct TesseraData {
    program_id: String,
    extracted_at: String,
    total_markets: usize,
    total_vaults: usize,
    vaults: Vec<VaultInfo>,
    markets: Vec<MarketInfo>,
    liquidity_summary: HashMap<String, TokenLiquidity>,
}

#[derive(Debug, Serialize, Deserialize)]
struct TokenLiquidity {
    mint: String,
    token_name: String,
    vault_count: usize,
    total_amount_raw: u64,
    total_amount_ui: f64,
    decimals: u8,
}

fn main() -> Result<()> {
    let rpc_url = "https://api.mainnet-beta.solana.com";
    println!("=== tessera v analyze ===\n");
    let client = RpcClient::new(rpc_url.to_string());

    let program_id = Pubkey::from_str(TESSERA_PROGRAM_ID)?;

    // get all program accounts
    let accounts = client.get_program_accounts(&program_id)?;
    println!("  found {} program-owned accounts\n", accounts.len());

    // find vaults using filtered query
    let vaults = find_vaults(&client, &program_id)?;
    println!("  Found {} vaults\n", vaults.len());

    // fetch mint information
    let vaults_with_decimals = fetch_mint_info(&client, vaults)?;
    println!("  processed {} mints\n", vaults_with_decimals.len());

    // analyze markets and map vaults
    let markets = analyze_markets(&accounts, &vaults_with_decimals)?;
    println!("  Analyzed {} markets\n", markets.len());

    // generate summary statistics
    let liquidity_summary = generate_liquidity_summary(&vaults_with_decimals);

    display_results(&vaults_with_decimals, &markets, &liquidity_summary);

    // export to JSON
    let export_data = TesseraData {
        program_id: TESSERA_PROGRAM_ID.to_string(),
        extracted_at: chrono::Utc::now().to_rfc3339(),
        total_markets: markets.len(),
        total_vaults: vaults_with_decimals.len(),
        vaults: vaults_with_decimals.clone(),
        markets: markets.clone(),
        liquidity_summary,
    };

    let json = serde_json::to_string_pretty(&export_data)?;
    fs::write("tessera_v_data.json", json)?;
    println!("\n✅ Complete data exported to: tessera_v_data.json");

    // create a simple CSV for vaults
    create_vault_csv(&vaults_with_decimals)?;
    println!("✅ Vault data exported to: tessera_v_vaults.csv");

    Ok(())
}

fn find_vaults(
    client: &RpcClient,
    program_id: &Pubkey,
) -> Result<Vec<(Pubkey, solana_sdk::account::Account)>> {
    let token_program_id = Pubkey::from_str("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA")?;

    let filters = vec![
        RpcFilterType::DataSize(165),
        RpcFilterType::Memcmp(Memcmp::new(
            32,
            MemcmpEncodedBytes::Base58(program_id.to_string()),
        )),
    ];

    let config = RpcProgramAccountsConfig {
        filters: Some(filters),
        account_config: RpcAccountInfoConfig {
            encoding: Some(UiAccountEncoding::Base64),
            ..RpcAccountInfoConfig::default()
        },
        ..RpcProgramAccountsConfig::default()
    };

    Ok(client.get_program_accounts_with_config(&token_program_id, config)?)
}

fn fetch_mint_info(
    client: &RpcClient,
    vaults: Vec<(Pubkey, solana_sdk::account::Account)>,
) -> Result<Vec<VaultInfo>> {
    let mut vault_infos = Vec::new();
    let mut mint_decimals_cache: HashMap<Pubkey, u8> = HashMap::new();

    for (vault_pubkey, account) in vaults {
        if account.data.len() != 165 {
            continue;
        }

        let mint = Pubkey::try_from(&account.data[0..32])?;
        let owner = Pubkey::try_from(&account.data[32..64])?;
        let amount = u64::from_le_bytes(account.data[64..72].try_into().unwrap());

        // fetch decimals from mint if not cached
        let decimals = if let Some(&cached) = mint_decimals_cache.get(&mint) {
            cached
        } else {
            let decimals = if let Ok(mint_account) = client.get_account(&mint) {
                if mint_account.data.len() >= 45 {
                    mint_account.data[44]
                } else {
                    0
                }
            } else {
                0
            };
            mint_decimals_cache.insert(mint, decimals);
            decimals
        };

        let amount_ui = if decimals > 0 && decimals < 20 {
            amount as f64 / 10_f64.powi(decimals as i32)
        } else {
            amount as f64
        };

        let token_name = identify_token(&mint);

        vault_infos.push(VaultInfo {
            address: vault_pubkey.to_string(),
            mint: mint.to_string(),
            token_name,
            owner: owner.to_string(),
            amount_raw: amount,
            decimals,
            amount_ui,
            lamports: account.lamports,
        });
    }

    Ok(vault_infos)
}

fn analyze_markets(
    accounts: &[(Pubkey, solana_sdk::account::Account)],
    vaults: &[VaultInfo],
) -> Result<Vec<MarketInfo>> {
    let mut markets = Vec::new();
    let vault_addresses: HashSet<String> = vaults.iter().map(|v| v.address.clone()).collect();

    for (pubkey, account) in accounts {
        if account.data.len() == 1264 {
            // this is a market account
            let discriminator = if account.data.len() >= 8 {
                format!("0x{}", hex::encode(&account.data[0..8]))
            } else {
                "unknown".to_string()
            };

            // scan for vault references
            let mut vault_refs = Vec::new();

            for offset in (8..account.data.len().saturating_sub(32)).step_by(1) {
                if let Ok(candidate) = Pubkey::try_from(&account.data[offset..offset + 32]) {
                    let candidate_str = candidate.to_string();
                    if vault_addresses.contains(&candidate_str) {
                        if let Some(vault) = vaults.iter().find(|v| v.address == candidate_str) {
                            vault_refs.push(VaultReference {
                                offset,
                                vault_address: candidate_str.clone(),
                                token_name: vault.token_name.clone(),
                            });
                        }
                    }
                }
            }

            markets.push(MarketInfo {
                address: pubkey.to_string(),
                data_length: account.data.len(),
                discriminator,
                lamports: account.lamports,
                vault_references: vault_refs,
            });
        }
    }

    Ok(markets)
}

fn generate_liquidity_summary(vaults: &[VaultInfo]) -> HashMap<String, TokenLiquidity> {
    let mut summary: HashMap<String, TokenLiquidity> = HashMap::new();

    for vault in vaults {
        summary
            .entry(vault.mint.clone())
            .and_modify(|liq| {
                liq.vault_count += 1;
                liq.total_amount_raw += vault.amount_raw;
                liq.total_amount_ui += vault.amount_ui;
            })
            .or_insert(TokenLiquidity {
                mint: vault.mint.clone(),
                token_name: vault.token_name.clone(),
                vault_count: 1,
                total_amount_raw: vault.amount_raw,
                total_amount_ui: vault.amount_ui,
                decimals: vault.decimals,
            });
    }

    summary
}

fn display_results(
    vaults: &[VaultInfo],
    markets: &[MarketInfo],
    liquidity: &HashMap<String, TokenLiquidity>,
) {
    println!("{}", "=".repeat(80));
    println!("VAULT SUMMARY");
    println!("{}", "=".repeat(80));

    for (i, vault) in vaults.iter().enumerate() {
        println!("\nVault #{}: {}", i + 1, vault.address);
        println!(
            "  Token: {} ({})",
            if vault.token_name.is_empty() {
                "Unknown"
            } else {
                &vault.token_name
            },
            vault.mint
        );
        println!("  Balance: {} (raw: {})", vault.amount_ui, vault.amount_raw);
        println!("  Decimals: {}", vault.decimals);
    }

    println!("\n{}", "=".repeat(80));
    println!("MARKET SUMMARY");
    println!("{}", "=".repeat(80));

    let markets_with_vaults: Vec<_> = markets
        .iter()
        .filter(|m| !m.vault_references.is_empty())
        .collect();

    println!(
        "\nMarkets with vault references: {}/{}",
        markets_with_vaults.len(),
        markets.len()
    );

    for (i, market) in markets_with_vaults.iter().enumerate() {
        println!("\nMarket #{}: {}", i + 1, market.address);
        println!("  Discriminator: {}", market.discriminator);
        println!("  Vaults ({}):", market.vault_references.len());
        for vref in &market.vault_references {
            println!(
                "    [0x{:04x}] {} ({})",
                vref.offset,
                vref.vault_address,
                if vref.token_name.is_empty() {
                    "Unknown"
                } else {
                    &vref.token_name
                }
            );
        }
    }

    println!("\n{}", "=".repeat(80));
    println!("LIQUIDITY BY TOKEN");
    println!("{}", "=".repeat(80));

    let mut liquidity_vec: Vec<_> = liquidity.values().collect();
    liquidity_vec.sort_by(|a, b| b.total_amount_ui.partial_cmp(&a.total_amount_ui).unwrap());

    for liq in liquidity_vec {
        println!(
            "\n{}",
            if liq.token_name.is_empty() {
                "Unknown Token"
            } else {
                &liq.token_name
            }
        );
        println!("  Mint: {}", liq.mint);
        println!("  Vaults: {}", liq.vault_count);
        println!("  Total: {} tokens", liq.total_amount_ui);
    }

    println!("\n{}", "=".repeat(80));
    println!("STATISTICS");
    println!("{}", "=".repeat(80));
    println!("Total Markets: {}", markets.len());
    println!("Total Vaults: {}", vaults.len());
    println!("Total Token Types: {}", liquidity.len());
    println!("Markets with vault refs: {}", markets_with_vaults.len());
    println!(
        "Markets without vault refs: {}",
        markets.len() - markets_with_vaults.len()
    );
}

fn create_vault_csv(vaults: &[VaultInfo]) -> Result<()> {
    let mut csv = String::from("address,mint,token_name,amount_ui,amount_raw,decimals,lamports\n");

    for vault in vaults {
        csv.push_str(&format!(
            "{},{},{},{},{},{},{}\n",
            vault.address,
            vault.mint,
            if vault.token_name.is_empty() {
                "Unknown"
            } else {
                &vault.token_name
            },
            vault.amount_ui,
            vault.amount_raw,
            vault.decimals,
            vault.lamports
        ));
    }

    fs::write("tessera_v_vaults.csv", csv)?;
    Ok(())
}

fn identify_token(mint: &Pubkey) -> String {
    let mint_str = mint.to_string();

    match mint_str.as_str() {
        "So11111111111111111111111111111111111111112" => "Wrapped SOL".to_string(),
        "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v" => "USDC".to_string(),
        "Es9vMFrzaCERmJfrF4H2FYD4KCoNkY11McCe8BenwNYB" => "USDT".to_string(),
        "mSoLzYCxHdYgdzU16g5QSh3i5K3z3KZK7ytfqcJm7So" => "mSOL".to_string(),
        "7dHbWXmci3dT8UFYWYZweBLXgycu7Y3iL6trKn1Y7ARj" => "stSOL".to_string(),
        "J1toso1uCk3RLmjorhTtrVwY9HJ7X8V9yYac6Y7kGCPn" => "jitoSOL".to_string(),
        "bSo13r4TkiE4KumL71LsHTPpL2euBYLFx6h9HP3piy1" => "bSOL".to_string(),
        "7vfCXTUXx5WJV5JADk17DUJ4ksgau7utNKj4b963voxs" => "ETH (Wormhole)".to_string(),
        "9n4nbM75f5Ui33ZbPYXn59EwSgE8CGsHtAeTH5YFeJ9E" => "BTC (Wormhole)".to_string(),
        _ => String::new(),
    }
}
