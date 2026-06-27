//! Pool account registry.
//!
//! Reads `<dex_dir>/<DEX_NAME>/<pool>.toml` files at startup and returns:
//!   - `all_accounts` — every static pubkey to pre-fetch via RPC so the sim
//!     cache is fully populated before the first trade
//!   - `subscribe_accounts` — vault accounts that change on every swap and
//!     must be subscribed individually on Yellowstone for live updates
//!     (the Yellowstone owner-filter already covers accounts owned by DEX
//!     programs; vaults are owned by SPL Token and need a direct subscription)
//!
//! Directory layout:
//!   dex_dir/
//!     Goonfi_V2/
//!       hype_usdc.toml
//!       wsol_usdc.toml
//!     SomeOtherDex/
//!       ...
//!
//! Files starting with `_` (e.g. `_template.toml`) are skipped.

use serde::Deserialize;
use solana_sdk::pubkey::Pubkey;
use std::path::Path;
use tracing::{info, warn};

#[derive(Deserialize)]
struct PoolFile {
    name: Option<String>,
    market: Option<String>,
    vault_a: Option<String>,
    vault_b: Option<String>,
    mint_a: Option<String>,
    mint_b: Option<String>,
    #[serde(default)]
    extra: Vec<String>,
}

pub struct DexPools {
    /// Every static account to pre-fetch via RPC at startup.
    pub all_accounts: Vec<Pubkey>,
    /// Vault accounts to subscribe for live Yellowstone updates.
    /// These change on every swap and must be kept fresh.
    pub subscribe_accounts: Vec<Pubkey>,
    /// Address Lookup Table accounts referenced by these pools. Pre-fetched
    /// into the AltCache at startup so the sim never blocks on a first-hit RPC.
    pub alt_addresses: Vec<Pubkey>,
}

/// Load all pool files from `dex_dir/<DEX>/<pool>.toml`.
/// Returns an empty `DexPools` if the directory does not exist.
pub fn load(dex_dir: &str) -> DexPools {
    let dex_path = Path::new(dex_dir);
    if !dex_path.exists() {
        return DexPools {
            all_accounts: vec![],
            subscribe_accounts: vec![],
            alt_addresses: vec![],
        };
    }

    let mut all: Vec<Pubkey> = Vec::new();
    let mut subs: Vec<Pubkey> = Vec::new();
    let mut pool_count = 0usize;

    let dex_entries = match std::fs::read_dir(dex_path) {
        Ok(e) => e,
        Err(e) => {
            warn!(dex_dir, error = %e, "cannot read dex_dir");
            return DexPools { all_accounts: all, subscribe_accounts: subs, alt_addresses: vec![] };
        }
    };

    for dex_entry in dex_entries.flatten() {
        if !dex_entry.file_type().map_or(false, |t| t.is_dir()) {
            continue;
        }
        let dex_name = dex_entry.file_name();
        let pool_entries = match std::fs::read_dir(dex_entry.path()) {
            Ok(e) => e,
            Err(_) => continue,
        };

        for pool_entry in pool_entries.flatten() {
            let path = pool_entry.path();
            // Skip template files and non-TOML files
            let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if fname.starts_with('_') || path.extension().and_then(|e| e.to_str()) != Some("toml") {
                continue;
            }

            let content = match std::fs::read_to_string(&path) {
                Ok(s) => s,
                Err(e) => {
                    warn!(path = %path.display(), error = %e, "cannot read pool file");
                    continue;
                }
            };

            let pool: PoolFile = match toml::from_str(&content) {
                Ok(p) => p,
                Err(e) => {
                    warn!(path = %path.display(), error = %e, "invalid pool TOML");
                    continue;
                }
            };

            let pool_name = pool.name.as_deref().unwrap_or(fname);
            let mut parsed = 0usize;

            let mut push = |s: Option<&str>, is_vault: bool| {
                let s = match s { Some(s) => s, None => return };
                match Pubkey::try_from(s) {
                    Ok(pk) => {
                        all.push(pk);
                        if is_vault { subs.push(pk); }
                        parsed += 1;
                    }
                    Err(_) => warn!(
                        dex = ?dex_name, pool = pool_name, addr = s,
                        "invalid pubkey in pool file — skipped"
                    ),
                }
            };

            push(pool.market.as_deref(), false);
            push(pool.vault_a.as_deref(), true);   // vault → live subscription
            push(pool.vault_b.as_deref(), true);   // vault → live subscription
            push(pool.mint_a.as_deref(), false);
            push(pool.mint_b.as_deref(), false);
            for addr in &pool.extra {
                push(Some(addr.as_str()), false);
            }

            info!(
                dex = ?dex_name, pool = pool_name,
                accounts = parsed,
                "pool loaded"
            );
            pool_count += 1;
        }
    }

    // Deduplicate — mints and global protocol accounts appear across pools
    all.sort_unstable();
    all.dedup();
    subs.sort_unstable();
    subs.dedup();

    info!(
        pools = pool_count,
        prefetch = all.len(),
        live_subs = subs.len(),
        "dex pool registry loaded"
    );

    DexPools { all_accounts: all, subscribe_accounts: subs, alt_addresses: vec![] }
}

/// Load pools from a JSON file produced by the Metis/Jupiter pool dumper.
///
/// This is the **automatic** path (preferred over hand-written per-pool TOMLs):
/// drop the array of `{ pubkey, owner, params }` objects at `path` and every
/// account the sim needs is registered without manual work.
///
/// Classification (matches how LiteSVM forking tools inject mainnet state —
/// fetch the account, `set_account` it into the VM):
///   • `addressLookupTableAddress` → AltCache pre-fetch **and** account pre-fetch
///     (the raw ALT account is injected into the SVM so v0 lookups expand).
///   • token mints (WSOL/USDC) and any `*Program*` id → pre-fetch only
///     (static; programs are loaded from `.so`, mints never change).
///   • the pool `pubkey` is owned by a DEX program so the Yellowstone
///     owner-filter already streams it live; we still pre-fetch it.
///   • everything else (vaults `tokenAccountA/B`, oracle, state, tickmap,
///     global, protocolTokenFee, nested vault objects, …) → pre-fetch **and**
///     live-subscribe, because these mutate on every swap and the owner-filter
///     does NOT cover SPL-Token-owned vaults.
///
/// Returns empty (with a warning) if the file is missing or unparseable, so a
/// misconfigured path never crashes startup.
pub fn load_pools_json(path: &str) -> DexPools {
    if !Path::new(path).exists() {
        return DexPools { all_accounts: vec![], subscribe_accounts: vec![], alt_addresses: vec![] };
    }

    let content = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => {
            warn!(path, error = %e, "cannot read pools json");
            return DexPools { all_accounts: vec![], subscribe_accounts: vec![], alt_addresses: vec![] };
        }
    };

    let pools: serde_json::Value = match serde_json::from_str(&content) {
        Ok(v) => v,
        Err(e) => {
            warn!(path, error = %e, "invalid pools json");
            return DexPools { all_accounts: vec![], subscribe_accounts: vec![], alt_addresses: vec![] };
        }
    };

    let arr = match pools.as_array() {
        Some(a) => a,
        None => {
            warn!(path, "pools json is not an array");
            return DexPools { all_accounts: vec![], subscribe_accounts: vec![], alt_addresses: vec![] };
        }
    };

    // Token mints in this dataset — pre-fetched but never live-subscribed.
    const WSOL: &str = "So11111111111111111111111111111111111111112";
    const USDC: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";

    let mut all: Vec<Pubkey> = Vec::new();
    let mut subs: Vec<Pubkey> = Vec::new();
    let mut alts: Vec<Pubkey> = Vec::new();
    let mut pool_count = 0usize;

    // Recursively walk a `params` value, classifying every base58 pubkey by its
    // JSON key. `key` is the key the current value was stored under (None for
    // array elements, which inherit the parent key).
    fn walk(
        val: &serde_json::Value,
        key: &str,
        all: &mut Vec<Pubkey>,
        subs: &mut Vec<Pubkey>,
        alts: &mut Vec<Pubkey>,
    ) {
        match val {
            serde_json::Value::String(s) => {
                let pk = match Pubkey::try_from(s.as_str()) {
                    Ok(pk) => pk,
                    Err(_) => return, // not a pubkey (name, number-as-string, sysvar text, …)
                };
                if key.ends_with("_name") {
                    return;
                }
                if key == "addressLookupTableAddress" {
                    alts.push(pk);
                    all.push(pk); // raw ALT account is also injected into the SVM
                    return;
                }
                all.push(pk);
                let is_mint = s == WSOL || s == USDC;
                // `*Program*` keys carry executable program ids; mints are static.
                let is_program = key.contains("Program") || key.contains("program");
                if !is_mint && !is_program {
                    subs.push(pk);
                }
            }
            serde_json::Value::Object(map) => {
                for (k, v) in map {
                    walk(v, k, all, subs, alts);
                }
            }
            serde_json::Value::Array(items) => {
                for v in items {
                    walk(v, key, all, subs, alts);
                }
            }
            _ => {}
        }
    }

    for pool in arr {
        // Pool account: owned by a DEX program → streamed by the owner-filter,
        // but pre-fetch + subscribe so it is hot before the first trade.
        if let Some(pk) = pool.get("pubkey").and_then(|v| v.as_str()).and_then(|s| Pubkey::try_from(s).ok()) {
            all.push(pk);
            subs.push(pk);
        }
        // `owner` is a program id loaded from .so — never an account to inject.
        if let Some(params) = pool.get("params") {
            walk(params, "", &mut all, &mut subs, &mut alts);
        }
        pool_count += 1;
    }

    all.sort_unstable();
    all.dedup();
    subs.sort_unstable();
    subs.dedup();
    alts.sort_unstable();
    alts.dedup();

    info!(
        path,
        pools = pool_count,
        prefetch = all.len(),
        live_subs = subs.len(),
        alts = alts.len(),
        "pools json loaded"
    );

    DexPools { all_accounts: all, subscribe_accounts: subs, alt_addresses: alts }
}
