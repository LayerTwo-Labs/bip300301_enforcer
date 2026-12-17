//! Restarting the enforcer on a wallet whose persisted seed is encrypted.
//!
//! An encrypted wallet is locked at startup: nothing loads it until the
//! UnlockWallet RPC arrives with the password. But the tip-chasing enforcer
//! task is spawned before the Connect RPC server, and the first task to
//! return an error takes the whole process down with it -- so a wallet half
//! that treated "locked" as a hard error put UnlockWallet permanently out of
//! reach, and made an encrypted wallet impossible to restart at all.
//!
//! What has to hold: the enforcer comes up on an encrypted wallet, keeps
//! connecting blocks while it is locked, serves UnlockWallet, and the wallet
//! then catches up across the gap it slept through without losing its coins.

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use bdk_wallet::bip39::{Language, Mnemonic};
use bip300301_enforcer_lib::{
    proto::mainchain::{CreateNewAddressRequest, GetBalanceRequest, UnlockWalletRequest},
    wallet::mnemonic::{EncryptedMnemonic, KdfParams},
};
use futures::channel::mpsc;
use jsonrpsee::{core::client::ClientT as _, rpc_params};

use crate::{
    integration_test::{fund_enforcer, wait_for_validator_tip, wait_for_wallet_sync},
    setup::{
        DummySidechain, Mode, Network, PostSetup, PreSetup, SetupOpts, send_and_wait_for_mempool,
    },
    util::BinPaths,
};

pub const TEST_NAME: &str = "wallet_encrypted_restart";

const PASSWORD: &str = "correct horse battery staple";

/// Blocks mined between the restart and the unlock. Each one is connected
/// while the wallet is locked, and each one is a chance for the enforcer to
/// die before UnlockWallet can be called.
const BLOCKS_WHILE_LOCKED: u32 = 3;

fn seed_path(enforcer_dir: &Path) -> PathBuf {
    crate::setup::enforcer_regtest_wallet_dir(enforcer_dir).join("seed.json")
}

/// Rewrite `seed.json` in place, replacing the plaintext mnemonic the harness
/// auto-created with that same mnemonic encrypted under [`PASSWORD`]. The
/// mnemonic itself does not change, so the wallet database beside it still
/// opens under the descriptor it was persisted with -- the only difference is
/// that the enforcer can no longer load it unasked.
fn encrypt_persisted_seed(enforcer_dir: &Path) -> anyhow::Result<()> {
    let path = seed_path(enforcer_dir);
    let raw =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let mut seed_file: serde_json::Value =
        serde_json::from_str(&raw).with_context(|| format!("parsing {}", path.display()))?;
    let mnemonic = {
        let Some(plaintext) = seed_file["seed"]["mnemonic"].as_str() else {
            anyhow::bail!("{} holds no plaintext mnemonic: {raw}", path.display());
        };
        Mnemonic::parse_in(Language::English, plaintext)
            .map_err(|err| anyhow::anyhow!("parsing the persisted mnemonic: {err}"))?
    };
    let encrypted =
        EncryptedMnemonic::encrypt(&mut rand::rng(), &mnemonic, PASSWORD, KdfParams::CURRENT)
            .map_err(|err| anyhow::anyhow!("encrypting the persisted mnemonic: {err}"))?;
    let kdf = encrypted.kdf;
    seed_file["seed"] = serde_json::json!({
        "type": "encrypted",
        "initialization_vector": hex::encode(encrypted.initialization_vector),
        "ciphertext_mnemonic": hex::encode(encrypted.ciphertext_mnemonic),
        "key_salt": hex::encode(encrypted.key_salt),
        "kdf": {
            "memory_kib": kdf.memory_kib,
            "iterations": kdf.iterations,
            "parallelism": kdf.parallelism,
        },
    });
    std::fs::write(&path, serde_json::to_string_pretty(&seed_file)?)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// Mine `blocks` blocks to an address of bitcoind's own wallet, so that the
/// enforcer's balance can only be moved by coinbases maturing, never by new
/// ones being paid to it.
async fn mine_blocks(post_setup: &PostSetup, blocks: u32) -> anyhow::Result<()> {
    let address: String = post_setup
        .bitcoind_client
        .request("getnewaddress", rpc_params![])
        .await?;
    let _block_hashes: Vec<bitcoin::BlockHash> = post_setup
        .bitcoind_client
        .request("generatetoaddress", rpc_params![blocks, address])
        .await?;
    Ok(())
}

/// A wallet RPC made while the wallet is locked must be turned away as
/// such, not panic on a wallet that is not there.
fn ensure_rejected_as_locked<T>(
    rpc: &str,
    result: Result<T, connectrpc::ConnectError>,
) -> anyhow::Result<()> {
    let Err(status) = result else {
        anyhow::bail!("{rpc} succeeded on a locked wallet");
    };
    anyhow::ensure!(
        status.to_string().contains("enforcer wallet not unlocked"),
        "expected {rpc} on a locked wallet to be rejected as not unlocked, got: {status}"
    );
    Ok(())
}

/// UnlockWallet calls sent at once. Each would run its own Argon2 derivation
/// if the enforcer let them.
const CONCURRENT_UNLOCKS: usize = 4;

/// Of concurrent UnlockWallet calls, exactly one may unlock. Those that
/// arrive while it derives the key are turned away with ABORTED, and any that
/// arrive after it finishes find the wallet already unlocked.
fn ensure_one_unlock_runs<T>(
    results: Vec<Result<T, connectrpc::ConnectError>>,
) -> anyhow::Result<()> {
    let mut unlocked = 0;
    let mut aborted = 0;
    for result in results {
        match result {
            Ok(_) => unlocked += 1,
            Err(status) if status.code == connectrpc::ErrorCode::Aborted => aborted += 1,
            Err(status) if status.code == connectrpc::ErrorCode::AlreadyExists => (),
            Err(status) => anyhow::bail!("unexpected UnlockWallet failure: {status}"),
        }
    }
    anyhow::ensure!(
        unlocked == 1,
        "exactly one concurrent UnlockWallet must unlock, {unlocked} did"
    );
    anyhow::ensure!(
        aborted > 0,
        "UnlockWallet calls made while another derives the key must fail with ABORTED, none did"
    );
    Ok(())
}

pub async fn test_wallet_encrypted_restart(bin_paths: BinPaths) -> anyhow::Result<()> {
    let (res_tx, _res_rx) = mpsc::unbounded();
    let pre_setup = PreSetup::new(bin_paths.clone(), Network::Regtest)?;
    let setup_opts: SetupOpts = SetupOpts::default();
    // `Mode::NoMempool`: the mempool-backed wallet task refuses to start
    // without a loaded wallet by design, which is a deliberate gate on a
    // different code path than the tip-chasing one under test here.
    let mut post_setup = pre_setup
        .setup(Mode::NoMempool, setup_opts, res_tx.clone())
        .await?;

    let () = fund_enforcer::<DummySidechain>(&mut post_setup).await?;
    let () = wait_for_wallet_sync(&mut post_setup).await?;
    let balance_before = post_setup
        .wallet_service_client
        .get_balance(GetBalanceRequest::default())
        .await?
        .into_owned();
    anyhow::ensure!(
        balance_before.confirmed_sats > 0,
        "the wallet must hold coins, or losing sight of them would not show up \
         here: {balance_before:?}",
    );

    // Encrypt while the enforcer is down, so what it starts on afterwards is
    // indistinguishable from a wallet an operator created encrypted to begin
    // with.
    post_setup.kill_enforcer().await?;
    let () = encrypt_persisted_seed(&post_setup.directories.enforcer_dir)?;

    tracing::info!("restarting enforcer on an encrypted (locked) wallet");
    post_setup
        .restart_enforcer(&bin_paths, Vec::<String>::new(), res_tx.clone())
        .await
        .context(
            "the enforcer must come up on an encrypted wallet and serve gRPC, \
             not exit before UnlockWallet can be reached",
        )?;

    // Blocks connected while the wallet is locked must advance the validator,
    // not kill the task connecting them.
    let () = mine_blocks(&post_setup, BLOCKS_WHILE_LOCKED).await?;
    wait_for_validator_tip(&post_setup)
        .await
        .context("the enforcer must keep connecting blocks while its wallet is locked")?;

    // GetBalance takes the wallet read lock, CreateNewAddress the write lock.
    let () = ensure_rejected_as_locked(
        "GetBalance",
        post_setup
            .wallet_service_client
            .get_balance(GetBalanceRequest::default())
            .await,
    )?;
    let () = ensure_rejected_as_locked(
        "CreateNewAddress",
        post_setup
            .wallet_service_client
            .create_new_address(CreateNewAddressRequest::default())
            .await,
    )?;

    tracing::info!("unlocking the wallet with {CONCURRENT_UNLOCKS} concurrent calls");
    let () = ensure_one_unlock_runs(
        futures::future::join_all((0..CONCURRENT_UNLOCKS).map(|_| {
            post_setup
                .wallet_service_client
                .unlock_wallet(UnlockWalletRequest {
                    password: PASSWORD.to_owned(),
                })
        }))
        .await,
    )
    .context("UnlockWallet must be reachable on a restarted encrypted wallet")?;

    // The periodic wallet sync is disabled in this harness, so the wallet
    // closes the gap it slept through on the next connected block.
    let () = mine_blocks(&post_setup, 1).await?;
    wait_for_wallet_sync(&mut post_setup)
        .await
        .context("the unlocked wallet must catch up across the blocks it stayed locked for")?;

    let balance_after = post_setup
        .wallet_service_client
        .get_balance(GetBalanceRequest::default())
        .await?
        .into_owned();
    anyhow::ensure!(
        balance_after.confirmed_sats >= balance_before.confirmed_sats,
        "the wallet must still see its coins after the encrypted restart.\n \
         before: {balance_before:?}\n after:  {balance_after:?}",
    );

    // Unlocking rebuilds the signing keys from the decrypted seed, so a
    // spend proves they came back with the wallet.
    let () = send_and_wait_for_mempool(&mut post_setup)
        .await
        .context("an unlocked wallet must be able to sign")?;

    drop(post_setup);
    Ok(())
}
