//! Shielded CSV follower (feature `shielded`): deposits to the slot become
//! issuance, aggregate nullifiers are accumulated, the mempool policy keeps
//! invalid aggregates out of the enforcer's templates, and a reorg undoes the
//! nullifiers while the archive keeps the reorganised accumulator value.
//!
//! Ported from `scripts/regtest-shielded.sh` in cusf-shield, steps 1–4. The
//! restart and the wallet flow stay in that script.

use anyhow::Context as _;
use bip300301_enforcer_lib::proto::{
    self,
    mainchain::{CreateDepositTransactionRequest, CreateDepositTransactionResponse},
};
use bitcoin::{Amount, OutPoint, Transaction, TxOut, Txid};
use jsonrpsee::{
    core::client::ClientT as _,
    http_client::{HttpClient, HttpClientBuilder},
    rpc_params,
};
use scsv_primitives::{
    commitment::Commitment, encoding::AggregateNullifier, halfagg, nisshac, schnorr::Keypair,
    state_update_msg,
};
use serde_json::Value;

use crate::{
    integration_test::{activate_sidechain, fund_enforcer, propose_sidechain},
    mine::{MiningPolicy, mine},
    setup::{
        DummySidechain, PostSetup, Sidechain as _, best_block_hash, generate_empty_block,
        invalidate_block, sign_with_core_wallet, wait_for_tx_in_mempool, wait_until,
    },
};

/// An aggregate nullifier over `n` fresh keys, signature-valid.
fn aggregate(n: usize) -> AggregateNullifier {
    let msg = state_update_msg();
    let sigs: Vec<([u8; 32], [u8; 64])> = (0..n)
        .map(|_| {
            let kp = loop {
                if let Some(kp) = Keypair::from_secret_bytes(&rand::random()) {
                    break kp;
                }
            };
            (
                kp.public(),
                nisshac::sign(&kp, &msg, &rand::random(), &rand::random()).0,
            )
        })
        .collect();
    let t: Vec<(&[u8], &[u8], &[u8])> = sigs
        .iter()
        .map(|(pk, s)| (&pk[..], &msg[..], &s[..]))
        .collect();
    let agg = AggregateNullifier {
        pks: sigs.iter().map(|(pk, _)| *pk).collect(),
        aggsig: halfagg::aggregate(&t).expect("valid signatures"),
        fee_acct_comm: Commitment(rand::random()),
    };
    assert!(agg.verify());
    agg
}

/// Funds, signs and broadcasts a transaction with one zero-value output
/// carrying `script`, from bitcoind's wallet.
async fn publish(post_setup: &PostSetup, script: Vec<u8>) -> anyhow::Result<Txid> {
    #[derive(serde::Deserialize)]
    struct Funded {
        hex: String,
    }
    // Legacy serialization by hand: rust-bitcoin writes a transaction without
    // inputs in segwit form, which Core decodes as neither.
    let mut unfunded = Vec::new();
    unfunded.extend(2i32.to_le_bytes());
    unfunded.extend([0u8, 1]); // no inputs, one output
    unfunded.extend(bitcoin::consensus::encode::serialize(&TxOut {
        value: Amount::ZERO,
        script_pubkey: script.into(),
    }));
    unfunded.extend(0u32.to_le_bytes());
    let funded: Funded = post_setup
        .bitcoind_client
        .request(
            "fundrawtransaction",
            // No inputs yet: tell Core it is not a segwit serialization.
            rpc_params![
                hex::encode(unfunded),
                serde_json::json!({ "fee_rate": 10 }),
                false
            ],
        )
        .await
        .context("fundrawtransaction")?;
    let tx: Transaction = bitcoin::consensus::encode::deserialize_hex(&funded.hex)?;
    let signed = sign_with_core_wallet(&post_setup.bitcoind_client, &tx)
        .await
        .context("signrawtransactionwithwallet")?;
    let txid: Txid = post_setup
        .bitcoind_client
        .request(
            "sendrawtransaction",
            rpc_params![bitcoin::consensus::encode::serialize_hex(&signed)],
        )
        .await
        .context("sendrawtransaction")?;
    let () = wait_for_tx_in_mempool(&post_setup.bitcoind_client, &txid).await?;
    Ok(txid)
}

async fn create_deposit(
    post_setup: &mut PostSetup,
    address: &str,
    value: Amount,
) -> anyhow::Result<Txid> {
    let txid = post_setup
        .wallet_service_client
        .create_deposit_transaction(CreateDepositTransactionRequest {
            sidechain_id: proto::wrap_u32(DummySidechain::SIDECHAIN_NUMBER.0.into()),
            address: proto::wrap_string(address),
            value_sats: proto::wrap_u64(value.to_sat()),
            fee_sats: proto::wrap_u64(10_000),
        })
        .await?
        .into_owned()
        .txid
        .into_option()
        .ok_or_else(|| proto::Error::missing_field::<CreateDepositTransactionResponse>("txid"))?
        .decode::<CreateDepositTransactionResponse, _>("txid")?;
    let () = wait_for_tx_in_mempool(&post_setup.bitcoind_client, &txid).await?;
    Ok(txid)
}

/// The deposit output of `txid`: the output whose script starts with
/// `OP_DRIVECHAIN`.
async fn deposit_outpoint(post_setup: &PostSetup, txid: Txid) -> anyhow::Result<OutPoint> {
    let hex: String = post_setup
        .bitcoind_client
        .request("getrawtransaction", rpc_params![txid])
        .await
        .context("getrawtransaction")?;
    let tx: Transaction = bitcoin::consensus::encode::deserialize_hex(&hex)?;
    let vout = tx
        .output
        .iter()
        .position(|out| {
            !out.script_pubkey.is_op_return() && out.script_pubkey.as_bytes().len() <= 4
        })
        .ok_or_else(|| anyhow::anyhow!("no drivechain output in deposit {txid}"))?;
    Ok(OutPoint {
        txid,
        vout: vout as u32,
    })
}

struct Shielded(HttpClient);

impl Shielded {
    async fn call(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        let params = match params {
            Value::Array(items) => {
                let mut p = jsonrpsee::core::params::ArrayParams::new();
                for item in items {
                    p.insert(item)?;
                }
                p
            }
            _ => anyhow::bail!("params must be an array"),
        };
        Ok(self.0.request(method, params).await?)
    }

    /// Waits until the follower has connected bitcoind's best block.
    async fn wait_at_tip(&self, post_setup: &PostSetup) -> anyhow::Result<()> {
        wait_until("shielded follower at tip", || async {
            let tip = best_block_hash(&post_setup.bitcoind_client).await?;
            let info = self.call("shielded_getinfo", Value::Array(vec![])).await?;
            Ok(info["tip"].as_str() == Some(&tip.to_string()))
        })
        .await
    }

    async fn nullifier(&self, pk: &[u8; 32]) -> anyhow::Result<Value> {
        self.call(
            "shielded_getnullifier",
            serde_json::json!([hex::encode(pk)]),
        )
        .await
    }
}

pub async fn test_shielded(mut post_setup: PostSetup, rpc_port: u16) -> anyhow::Result<()> {
    let shielded =
        Shielded(HttpClientBuilder::default().build(format!("http://127.0.0.1:{rpc_port}"))?);

    // 1. Activate the slot and fund the enforcer's wallet.
    let (res_tx, _res_rx) = futures::channel::mpsc::unbounded();
    let sidechain = DummySidechain::setup((), &post_setup, res_tx).await?;
    let () = propose_sidechain::<DummySidechain>(&mut post_setup).await?;
    let () = activate_sidechain::<DummySidechain>(&mut post_setup).await?;
    let () = fund_enforcer::<DummySidechain>(&mut post_setup).await?;
    drop(sidechain);
    let () = shielded.wait_at_tip(&post_setup).await?;
    tracing::info!("Slot active, follower at tip");

    // 2. Deposits: a 32-byte commitment is accumulated, anything else ignored.
    let commitment = hex::encode(rand::random::<[u8; 32]>());
    let good = create_deposit(&mut post_setup, &commitment, Amount::from_sat(1_000_000)).await?;
    let bad = create_deposit(
        &mut post_setup,
        "not-a-commitment",
        Amount::from_sat(500_000),
    )
    .await?;
    let () = mine::<DummySidechain>(&mut post_setup, 1, MiningPolicy::SILENT).await?;
    let () = shielded.wait_at_tip(&post_setup).await?;
    let good = deposit_outpoint(&post_setup, good).await?;
    let bad = deposit_outpoint(&post_setup, bad).await?;
    let got = shielded
        .call(
            "shielded_getdeposit",
            serde_json::json!([good.txid, good.vout]),
        )
        .await?;
    anyhow::ensure!(
        got["address"] == commitment.as_str(),
        "deposit not accumulated: {got}"
    );
    anyhow::ensure!(got["value_sat"] == 1_000_000, "deposit value: {got}");
    let got = shielded
        .call(
            "shielded_getdeposit",
            serde_json::json!([bad.txid, bad.vout]),
        )
        .await?;
    anyhow::ensure!(
        got.is_null(),
        "malformed-address deposit was accumulated: {got}"
    );
    tracing::info!("Deposit accumulated, malformed deposit ignored");

    // 3. Aggregate nullifiers, mined through the enforcer's templates.
    let agg = aggregate(2);
    let script = agg.to_op_return_script().as_bytes().to_vec();
    let _ = publish(&post_setup, script.clone()).await?;
    let () = mine::<DummySidechain>(&mut post_setup, 1, MiningPolicy::SILENT).await?;
    let () = shielded.wait_at_tip(&post_setup).await?;
    let nblock = best_block_hash(&post_setup.bitcoind_client).await?;
    let n1 = shielded.nullifier(&agg.pks[0]).await?;
    anyhow::ensure!(
        !n1.is_null() && !shielded.nullifier(&agg.pks[1]).await?.is_null(),
        "nullifiers not accumulated"
    );
    let acc1 = shielded
        .call("shielded_getinfo", serde_json::json!([]))
        .await?["acc_value"]
        .clone();
    tracing::info!(loc = %n1["loc"], "2 nullifiers accumulated");

    // The same aggregate again: the first occurrence wins.
    let _ = publish(&post_setup, script).await?;
    // A bad signature (last byte of s, just before the 32-byte fee_acct_comm)
    // and a malformed payload (the SCSV tag, n = 1, then 10 bytes).
    let bad_agg = aggregate(1);
    let mut bad_script = bad_agg.to_op_return_script().as_bytes().to_vec();
    let at = bad_script.len() - 33;
    bad_script[at] ^= 1;
    let bad_tx = publish(&post_setup, bad_script).await?;
    let mal_tx = publish(
        &post_setup,
        hex::decode("6a115343535601000100000000000000000000")?,
    )
    .await?;
    let () = mine::<DummySidechain>(&mut post_setup, 1, MiningPolicy::SILENT).await?;
    let () = shielded.wait_at_tip(&post_setup).await?;
    anyhow::ensure!(
        shielded.nullifier(&agg.pks[0]).await?["loc"] == n1["loc"],
        "duplicate nullifier replaced the first"
    );
    let mempool: Vec<Txid> = post_setup
        .bitcoind_client
        .request("getrawmempool", rpc_params![])
        .await?;
    anyhow::ensure!(
        mempool.contains(&bad_tx) && mempool.contains(&mal_tx),
        "the enforcer's template included an invalid aggregate (mempool: {mempool:?})"
    );
    tracing::info!("Duplicate ignored; mempool policy kept invalid aggregates out of the template");

    // Mined by bitcoind directly: consensus accepts, the follower skips them.
    let _block: Value = post_setup
        .bitcoind_client
        .request(
            "generateblock",
            rpc_params![post_setup.receive_address.to_string(), vec![bad_tx, mal_tx]],
        )
        .await?;
    let () = shielded.wait_at_tip(&post_setup).await?;
    anyhow::ensure!(
        shielded.nullifier(&bad_agg.pks[0]).await?.is_null(),
        "aggregate with a bad signature was accumulated"
    );
    tracing::info!("Invalid aggregates mined anyway are ignored");

    // 4. Reorg out the nullifiers' block.
    let () = invalidate_block(&post_setup.bitcoind_client, nblock).await?;
    for _ in 0..4 {
        let _ = generate_empty_block(
            &post_setup.bitcoind_client,
            &post_setup.receive_address.to_string(),
        )
        .await?;
    }
    let () = shielded.wait_at_tip(&post_setup).await?;
    anyhow::ensure!(
        shielded.nullifier(&agg.pks[0]).await?.is_null(),
        "nullifier survived the reorg"
    );
    let historic = shielded
        .call("shielded_isaccvaluehistoric", serde_json::json!([acc1]))
        .await?;
    anyhow::ensure!(historic == false, "stale accumulator value still historic");
    let distinct = shielded
        .call("shielded_provedistinct", serde_json::json!([acc1]))
        .await?;
    anyhow::ensure!(!distinct.is_null(), "reorganised value not in the archive");
    tracing::info!("Reorg removed the nullifiers; the archive proves the stale value distinct");

    // The aggregate is back in the mempool and is mined again.
    let () = mine::<DummySidechain>(&mut post_setup, 1, MiningPolicy::SILENT).await?;
    let () = shielded.wait_at_tip(&post_setup).await?;
    let n1b = shielded.nullifier(&agg.pks[0]).await?;
    anyhow::ensure!(
        !n1b.is_null(),
        "nullifier not re-accumulated after the reorg"
    );
    anyhow::ensure!(
        n1b["loc"] != n1["loc"],
        "re-mined nullifier kept its old location"
    );
    tracing::info!(loc = %n1b["loc"], "Re-mined nullifier has a new location");
    Ok(())
}
