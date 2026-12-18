//! The enforcer's block template must respect the consensus signature
//! operation limit, not just the weight limit.
//!
//! The mempool is filled with transactions that are each standard, but
//! together carry more sigop cost than a block may hold while still fitting
//! by weight. Bitcoin Core then judges a block built from the enforcer's
//! template, through `getblocktemplate` proposal mode, which runs the same
//! checks as connecting the block. Padding the block's coinbase up to exactly
//! the limit, and then past it, shows that the sigop costs in the template
//! are the ones Core counts.

use std::collections::HashMap;

use bip300301_enforcer_lib::types::Thresholds;
use bitcoin::{
    Amount, OutPoint, Script, ScriptBuf, Sequence, Transaction, TxIn, TxOut, Txid, Witness,
    absolute::LockTime, hashes::Hash as _, opcodes::all as opcodes, script::PushBytesBuf,
    transaction::Version,
};
use bitcoin_jsonrpsee::client::{BlockTemplate, BlockTemplateRequest, CoinbaseTxnOrValue};
use cusf_enforcer_mempool::server::RpcClient as _;
use jsonrpsee::{core::client::ClientT as _, rpc_params};

use crate::{
    block_verdict::wait_for_enforcer_height,
    mine::{MiningPolicy, mine},
    setup::{
        DummySidechain, PostSetup, activate_funded_sidechain, broadcast_bundle, core_utxos,
        pending_bundles, restart_enforcer_with_defaults, sign_with_core_wallet,
        wait_for_tx_in_mempool,
    },
    test_blinded_m6_roundtrip::make_blinded_m6,
    test_withdrawal_payout::upvote_block,
};

pub const TEST_NAME: &str = "gbt_sigop_limit";
pub const WITHDRAWAL_TEST_NAME: &str = "gbt_sigop_limit_with_withdrawal";

/// 4 sigop cost each, as a legacy output script.
const P2PKH_OUTPUTS_PER_TX: usize = 2_800;
/// 8 * 2,800 * 4 = 89,600 sigop cost, over the 80,000 limit, at about
/// 3.05M weight, under the 4M limit.
const SIGOP_HEAVY_TXS: usize = 8;
/// How many of them fit in a block.
const SIGOP_HEAVY_TXS_PER_BLOCK: usize = 7;
const SIGOP_HEAVY_FEE: Amount = Amount::from_sat(200_000);
const OUTPUT_VALUE: Amount = Amount::from_sat(1_000);
/// Pays a higher feerate than the sigop-heavy txs, so txs with this fee are
/// selected first.
const SMALL_TX_FEE: Amount = Amount::from_sat(20_000);
/// Each P2WPKH input costs 1. This many make the total a multiple of 4, the
/// cost of a legacy sigop, so that the coinbase can be padded to the limit.
const CANARY_INPUTS: usize = 3;
const FUNDED_VALUE: Amount = Amount::from_sat(1_000_000);
const MAX_BLOCK_SIGOPS_COST: u64 = 80_000;

async fn new_address(
    post_setup: &PostSetup,
    address_type: &str,
) -> anyhow::Result<bitcoin::Address> {
    let address: String = post_setup
        .bitcoind_client
        .request("getnewaddress", rpc_params!["", address_type])
        .await?;
    Ok(address
        .parse::<bitcoin::Address<_>>()?
        .require_network(post_setup.network.into())?)
}

/// Spends `utxos` to `outputs`, with the change last.
async fn unsigned_spend(
    post_setup: &PostSetup,
    utxos: &[(OutPoint, Amount)],
    mut outputs: Vec<TxOut>,
    fee: Amount,
) -> anyhow::Result<Transaction> {
    let value: Amount = utxos.iter().map(|(_, value)| *value).sum();
    let spent: Amount = outputs.iter().map(|txout| txout.value).sum();
    let change = value
        .checked_sub(spent + fee)
        .ok_or_else(|| anyhow::anyhow!("UTXOs worth {value} cannot pay {spent} + {fee}"))?;
    outputs.push(TxOut {
        value: change,
        script_pubkey: new_address(post_setup, "bech32").await?.script_pubkey(),
    });
    Ok(Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: utxos
            .iter()
            .map(|(outpoint, _)| TxIn {
                previous_output: *outpoint,
                script_sig: ScriptBuf::new(),
                sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                witness: Witness::new(),
            })
            .collect(),
        output: outputs,
    })
}

async fn signed_spend(
    post_setup: &PostSetup,
    utxos: &[(OutPoint, Amount)],
    outputs: Vec<TxOut>,
    fee: Amount,
) -> anyhow::Result<Transaction> {
    let unsigned = unsigned_spend(post_setup, utxos, outputs, fee).await?;
    sign_with_core_wallet(&post_setup.bitcoind_client, &unsigned).await
}

/// `0 IF <pubkeys> CHECKMULTISIG.. ENDIF 1`, which anyone can spend without a
/// signature. `pubkeys` applies to the first multisig only, each later one
/// counts as 20 sigops.
fn multisig_script(pubkeys: i64, multisigs: usize) -> ScriptBuf {
    let mut builder = ScriptBuf::builder()
        .push_int(0)
        .push_opcode(opcodes::OP_IF)
        .push_int(pubkeys);
    for _ in 0..multisigs {
        builder = builder.push_opcode(opcodes::OP_CHECKMULTISIG);
    }
    builder
        .push_opcode(opcodes::OP_ENDIF)
        .push_int(1)
        .into_script()
}

fn push_script(script: &Script) -> anyhow::Result<ScriptBuf> {
    Ok(ScriptBuf::builder()
        .push_slice(PushBytesBuf::try_from(script.to_bytes())?)
        .into_script())
}

/// A kind of output, and what spending it costs in sigops.
struct SpendKind {
    script_pubkey: ScriptBuf,
    /// `scriptSig` and witness. `None` if the wallet signs.
    unlock: Option<(ScriptBuf, Witness)>,
    sigop_cost: u64,
}

impl SpendKind {
    fn p2sh() -> anyhow::Result<Self> {
        let script = multisig_script(15, 1);
        Ok(Self {
            script_pubkey: script.to_p2sh(),
            unlock: Some((push_script(&script)?, Witness::new())),
            sigop_cost: 4 * 15,
        })
    }

    fn p2wsh(script: &Script, sigop_cost: u64) -> Self {
        let witness = Witness::from_slice(&[script.as_bytes()]);
        Self {
            script_pubkey: script.to_p2wsh(),
            unlock: Some((ScriptBuf::new(), witness)),
            sigop_cost,
        }
    }

    fn p2sh_p2wsh(script: &Script, sigop_cost: u64) -> anyhow::Result<Self> {
        let witness = Witness::from_slice(&[script.as_bytes()]);
        Ok(Self {
            script_pubkey: script.to_p2wsh().to_p2sh(),
            unlock: Some((push_script(&script.to_p2wsh())?, witness)),
            sigop_cost,
        })
    }
}

async fn spend_kinds(post_setup: &PostSetup) -> anyhow::Result<Vec<SpendKind>> {
    let mut kinds = vec![
        SpendKind::p2sh()?,
        SpendKind::p2wsh(&multisig_script(15, 1), 15),
        SpendKind::p2wsh(&multisig_script(1, 2), 21),
        SpendKind::p2sh_p2wsh(&multisig_script(15, 1), 15)?,
    ];
    for (address_type, sigop_cost) in [
        ("legacy", 0),
        ("p2sh-segwit", 1),
        ("bech32", 1),
        ("bech32m", 0),
    ] {
        kinds.push(SpendKind {
            script_pubkey: new_address(post_setup, address_type).await?.script_pubkey(),
            unlock: None,
            sigop_cost,
        });
    }
    Ok(kinds)
}

/// Broadcast a spend of `outpoint`, an output of `kind` worth
/// [`FUNDED_VALUE`].
async fn broadcast_spend_of_kind(
    post_setup: &PostSetup,
    kind: &SpendKind,
    outpoint: OutPoint,
) -> anyhow::Result<Txid> {
    let utxo = (outpoint, FUNDED_VALUE);
    let mut tx = unsigned_spend(post_setup, &[utxo], Vec::new(), SMALL_TX_FEE).await?;
    if let Some((script_sig, witness)) = &kind.unlock {
        tx.input[0].script_sig = script_sig.clone();
        tx.input[0].witness = witness.clone();
    } else {
        tx = sign_with_core_wallet(&post_setup.bitcoind_client, &tx).await?;
    }
    broadcast(post_setup, &tx).await
}

/// Mine `count` blocks with bitcoind, and wait for the enforcer to follow.
async fn mine_with_core(post_setup: &PostSetup, count: usize) -> anyhow::Result<()> {
    let address = new_address(post_setup, "bech32").await?;
    let _block_hashes: Vec<bitcoin::BlockHash> = post_setup
        .bitcoind_client
        .request("generatetoaddress", rpc_params![count, address.to_string()])
        .await?;
    let height: u32 = post_setup
        .bitcoind_client
        .request("getblockcount", rpc_params![])
        .await?;
    wait_for_enforcer_height(post_setup, height).await
}

async fn broadcast(post_setup: &PostSetup, tx: &Transaction) -> anyhow::Result<Txid> {
    let txid: Txid = post_setup
        .bitcoind_client
        .request(
            "sendrawtransaction",
            rpc_params![bitcoin::consensus::encode::serialize_hex(tx)],
        )
        .await?;
    let () = wait_for_tx_in_mempool(&post_setup.bitcoind_client, &txid).await?;
    Ok(txid)
}

async fn enforcer_template(post_setup: &PostSetup) -> anyhow::Result<BlockTemplate> {
    let mut request = BlockTemplateRequest::default();
    request.capabilities.insert("coinbasetxn".to_owned());
    crate::util::expect_block_template(post_setup.gbt_client.get_block_template(request).await?)
}

/// An unmined block from `template`, as a miner would build it before
/// grinding a nonce.
fn block_from_template(template: &BlockTemplate) -> anyhow::Result<bitcoin::Block> {
    let CoinbaseTxnOrValue::Txn(coinbase_txn) = &template.coinbase_txn_or_value else {
        anyhow::bail!("template has no `coinbasetxn`");
    };
    let txdata: Vec<Transaction> = std::iter::once(coinbase_txn)
        .chain(&template.transactions)
        .map(|tx| bitcoin::consensus::deserialize(&tx.data))
        .collect::<Result<_, _>>()?;
    let header = bitcoin::block::Header {
        version: template.version,
        prev_blockhash: template.prev_blockhash,
        merkle_root: bitcoin::TxMerkleNode::all_zeros(),
        time: std::cmp::max(template.current_time, template.mintime) as u32,
        bits: template.compact_target,
        nonce: 0,
    };
    let mut block = bitcoin::Block { header, txdata };
    block.header.merkle_root = block
        .compute_merkle_root()
        .ok_or_else(|| anyhow::anyhow!("template has no transactions"))?;
    Ok(block)
}

/// Bitcoin Core's verdict on `block`: `None` if it would accept it.
async fn core_verdict(
    post_setup: &PostSetup,
    block: &bitcoin::Block,
) -> anyhow::Result<Option<String>> {
    Ok(post_setup
        .bitcoind_client
        .request(
            "getblocktemplate",
            rpc_params![serde_json::json!({
                "mode": "proposal",
                "data": bitcoin::consensus::encode::serialize_hex(block),
                "rules": ["segwit"],
            })],
        )
        .await?)
}

/// `block`, with `sigops` more legacy sigops in its coinbase outputs.
fn with_coinbase_sigops(block: &bitcoin::Block, sigops: usize) -> anyhow::Result<bitcoin::Block> {
    let mut block = block.clone();
    block.txdata[0].output.push(TxOut {
        value: Amount::ZERO,
        script_pubkey: ScriptBuf::from_bytes(vec![opcodes::OP_CHECKSIG.to_u8(); sigops]),
    });
    block.header.merkle_root = block
        .compute_merkle_root()
        .ok_or_else(|| anyhow::anyhow!("block has no transactions"))?;
    Ok(block)
}

/// Check that Core accepts a block built from the enforcer's template, and that
/// the template holds as many sigop-heavy txs as fit.
async fn check_sigop_heavy_template(
    post_setup: &PostSetup,
    sigop_heavy_txids: &[Txid],
) -> anyhow::Result<(BlockTemplate, bitcoin::Block)> {
    let template = enforcer_template(post_setup).await?;
    let included = template
        .transactions
        .iter()
        .filter(|tx| sigop_heavy_txids.contains(&tx.txid))
        .count();
    let block = block_from_template(&template)?;
    let verdict = core_verdict(post_setup, &block).await?;
    anyhow::ensure!(
        verdict.is_none(),
        "Bitcoin Core rejects a block built from the enforcer's template, which \
         carries {included} sigop-heavy transactions: {verdict:?}"
    );
    anyhow::ensure!(
        included == SIGOP_HEAVY_TXS_PER_BLOCK,
        "the template carries {included} sigop-heavy transactions, \
         {SIGOP_HEAVY_TXS_PER_BLOCK} fit"
    );
    Ok((template, block))
}

/// Check the sigop costs in the enforcer's template against Core and
/// `expected_sigop_costs`, which holds every tx in the mempool.
async fn check_template(
    post_setup: &PostSetup,
    sigop_heavy_txids: &[Txid],
    expected_sigop_costs: &HashMap<Txid, u64>,
) -> anyhow::Result<()> {
    let (template, block) = check_sigop_heavy_template(post_setup, sigop_heavy_txids).await?;
    let left_out = SIGOP_HEAVY_TXS - SIGOP_HEAVY_TXS_PER_BLOCK;
    anyhow::ensure!(
        template.transactions.len() == expected_sigop_costs.len() - left_out,
        "the template should carry all small transactions, it carries {} transactions",
        template.transactions.len()
    );

    let mut sigop_cost = block.txdata[0].total_sigop_cost(|_| None) as u64;
    for tx in &template.transactions {
        let expected = expected_sigop_costs.get(&tx.txid).copied();
        anyhow::ensure!(
            expected.is_some() && tx.sigops == expected,
            "tx {} should have sigop cost {expected:?}, the template reports {:?}",
            tx.txid,
            tx.sigops
        );
        sigop_cost += expected.unwrap_or_default();
    }

    let unused = MAX_BLOCK_SIGOPS_COST - sigop_cost;
    anyhow::ensure!(
        unused.is_multiple_of(4),
        "sigop cost {sigop_cost} cannot be padded to exactly the limit"
    );
    let padding = (unused / 4) as usize;
    let verdict = core_verdict(post_setup, &with_coinbase_sigops(&block, padding)?).await?;
    anyhow::ensure!(
        verdict.is_none(),
        "Bitcoin Core rejects a block padded to a sigop cost of exactly \
         {MAX_BLOCK_SIGOPS_COST}: {verdict:?}"
    );
    let verdict = core_verdict(post_setup, &with_coinbase_sigops(&block, padding + 1)?).await?;
    anyhow::ensure!(
        verdict.as_deref() == Some("bad-blk-sigops"),
        "Bitcoin Core should reject a block one sigop over the limit, got {verdict:?}"
    );
    Ok(())
}

async fn broadcast_sigop_heavy_txs(
    post_setup: &PostSetup,
    utxos: Vec<(OutPoint, Amount)>,
) -> anyhow::Result<Vec<Txid>> {
    let outputs = vec![
        TxOut {
            value: OUTPUT_VALUE,
            script_pubkey: ScriptBuf::new_p2pkh(&bitcoin::PubkeyHash::all_zeros()),
        };
        P2PKH_OUTPUTS_PER_TX
    ];
    let mut txids = Vec::new();
    for utxo in utxos {
        let tx = signed_spend(post_setup, &[utxo], outputs.clone(), SIGOP_HEAVY_FEE).await?;
        txids.push(broadcast(post_setup, &tx).await?);
    }
    Ok(txids)
}

pub async fn test_gbt_sigop_limit(mut post_setup: PostSetup) -> anyhow::Result<()> {
    // The sigop-heavy txs, the canary, the funding tx and the unconfirmed
    // parent
    let utxos_needed = SIGOP_HEAVY_TXS + CANARY_INPUTS + 2;
    let () = mine_with_core(&post_setup, 100 + utxos_needed).await?;
    let mut utxos = core_utxos(&post_setup.bitcoind_client, Amount::ONE_BTC, utxos_needed).await?;
    let canary_utxos = utxos.split_off(SIGOP_HEAVY_TXS + 2);
    let parent_utxo = utxos.split_off(SIGOP_HEAVY_TXS + 1);
    let funding_utxo = utxos.split_off(SIGOP_HEAVY_TXS);

    let kinds = spend_kinds(&post_setup).await?;
    let funding_txid = {
        let outputs = kinds
            .iter()
            .map(|kind| TxOut {
                value: FUNDED_VALUE,
                script_pubkey: kind.script_pubkey.clone(),
            })
            .collect();
        let tx = signed_spend(&post_setup, &funding_utxo, outputs, SMALL_TX_FEE).await?;
        broadcast(&post_setup, &tx).await?
    };
    let () = mine_with_core(&post_setup, 1).await?;

    let mut expected_sigop_costs = HashMap::new();
    for (vout, kind) in kinds.iter().enumerate() {
        let outpoint = OutPoint::new(funding_txid, vout as u32);
        let txid = broadcast_spend_of_kind(&post_setup, kind, outpoint).await?;
        expected_sigop_costs.insert(txid, kind.sigop_cost);
    }
    // The spent output is in the mempool, not in the chain
    {
        let kind = SpendKind::p2sh()?;
        let outputs = vec![TxOut {
            value: FUNDED_VALUE,
            script_pubkey: kind.script_pubkey.clone(),
        }];
        let parent = signed_spend(&post_setup, &parent_utxo, outputs, SMALL_TX_FEE).await?;
        let parent_txid = broadcast(&post_setup, &parent).await?;
        expected_sigop_costs.insert(parent_txid, 1);
        let child_txid =
            broadcast_spend_of_kind(&post_setup, &kind, OutPoint::new(parent_txid, 0)).await?;
        expected_sigop_costs.insert(child_txid, kind.sigop_cost);
    }

    let sigop_heavy_txids = broadcast_sigop_heavy_txs(&post_setup, utxos).await?;
    expected_sigop_costs.extend(
        sigop_heavy_txids
            .iter()
            .map(|txid| (*txid, 4 * P2PKH_OUTPUTS_PER_TX as u64 + 1)),
    );
    // Sent last, so a template that carries it was built from a mempool
    // mirror that has seen every transaction above.
    let canary_txid = {
        let tx = signed_spend(&post_setup, &canary_utxos, Vec::new(), SMALL_TX_FEE).await?;
        broadcast(&post_setup, &tx).await?
    };
    expected_sigop_costs.insert(canary_txid, CANARY_INPUTS as u64);

    let () = crate::mine::wait_for_tx_in_block_template(&post_setup, &canary_txid).await?;
    let () = check_template(&post_setup, &sigop_heavy_txids, &expected_sigop_costs).await?;

    // The initial sync gets spent outputs from bitcoind's UTXO set, instead of
    // from the txs that created them.
    let () = restart_enforcer_with_defaults(&mut post_setup).await?;
    let () = crate::mine::wait_for_tx_in_block_template(&post_setup, &canary_txid).await?;
    check_template(&post_setup, &sigop_heavy_txids, &expected_sigop_costs).await
}

/// The enforcer adds a withdrawal payout to a block that is otherwise full of
/// sigops.
pub async fn test_gbt_sigop_limit_with_withdrawal(mut post_setup: PostSetup) -> anyhow::Result<()> {
    let (_sidechain, _sidechain_address) = activate_funded_sidechain(&mut post_setup).await?;
    let () = mine_with_core(&post_setup, 100 + SIGOP_HEAVY_TXS + 1).await?;
    let mut utxos = core_utxos(
        &post_setup.bitcoind_client,
        Amount::ONE_BTC,
        SIGOP_HEAVY_TXS + 1,
    )
    .await?;
    let canary_utxo = utxos.split_off(SIGOP_HEAVY_TXS);

    let payout = Amount::from_sat(60_000);
    let () = broadcast_bundle(&post_setup, &make_blinded_m6(1_000, payout)).await?;
    let () = mine::<DummySidechain>(&mut post_setup, 1, MiningPolicy::VOTE).await?;
    for _ in 0..=Thresholds::SHORT.withdrawal_bundle_inclusion_threshold {
        let _block_hash = upvote_block(&post_setup).await?;
    }
    anyhow::ensure!(
        pending_bundles(&post_setup).await? == 1,
        "the bundle should be payable, and not paid yet"
    );

    let sigop_heavy_txids = broadcast_sigop_heavy_txs(&post_setup, utxos).await?;
    let canary = signed_spend(&post_setup, &canary_utxo, Vec::new(), SMALL_TX_FEE).await?;
    let canary_txid = broadcast(&post_setup, &canary).await?;
    let () = crate::mine::wait_for_tx_in_block_template(&post_setup, &canary_txid).await?;

    let (_, block) = check_sigop_heavy_template(&post_setup, &sigop_heavy_txids).await?;
    let m6 = block.txdata.last().expect("the block has transactions");
    anyhow::ensure!(
        m6.output.iter().any(|txout| txout.value == payout),
        "the template does not end with the withdrawal payout"
    );
    Ok(())
}
